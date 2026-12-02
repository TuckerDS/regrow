// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Motor de escaneo/reparación/regeneración de regrow. Sigue el ciclo clásico
//! por sector de las utilidades de regeneración de sectores, con la semántica
//! propia de este programa:
//! - Modos: Scan (solo lectura), Repair (pulsos sobre problemáticos),
//!   Regenerate (rango completo).
//! - **Default no destructivo**: un sector ilegible NO se reescribe con ceros
//!   salvo `allow_data_loss` explícito.
//! - Hooks de ejecución (`RunHooks`): respaldo preventivo (`SectorBackup`),
//!   monitor de salud (`HealthMonitor`, p. ej. temperatura) y progreso
//!   (`progress`) para checkpoints/reanudación.
//! - Prescan: lectura bulk por bloques; los bloques lentos o con error se
//!   aíslan sector a sector. Opta a él Scan/Repair/Refresh (`opts.prescan`).
//! - Retardo: operación > umbral (default 200 ms).
//! - Bandas de latencia: umbrales b1<b2<b3<b4 ms clasifican
//!   las lecturas lentas en T1..T4. En el log: `T`(T1), `U`(T2), `V`(T3) y `X`
//!   para la peor banda T4 (el flag ya existente para "lento"). Con
//!   `bands: None` no hay clasificación:
//!   umbral único `delay` y los retardos solo cuentan (sin flag).
//! - Refresh: relectura + reescritura de los MISMOS bytes solo en sectores
//!   lentos (cualquier banda) o ilegibles (comportamiento `repair`); los sanos
//!   no se tocan, así que no necesita la puerta de desgaste SSD.
//! - Regeneración: read tolerante → read-back (con reintentos) → verificación
//!   (1 lectura + 3 pasadas extra). Éxito ⇒ 'R'; fallo final ⇒ 'B'.
//! - Barra de estado: 50 celdas (span = rango/50); glifos ░ idle, '█' avance,
//!   'T''U''V' bandas T1..T3, 'D' banda T4 (retardo), 'B' malo, 'R' recuperado.
//! - Registros: par S/L en los bordes del rango + corridas B/R agregadas
//!   `<sector>=<FLAG><run>` (gramática de registro compartida).

use std::time::{Duration, Instant};

use crate::backup::SectorBackup;
use crate::log::{Flag, Record};
use crate::source::{ChunkReader, MediaKind, SectorSource, SECTOR_SIZE};

pub const DEFAULT_DELAY_MS: u64 = 200; // umbral moderno de retardo (histórico: 500 ms)
pub const PROGRESS_FLUSH_SECS: u64 = 60; // guardado forzado del checkpoint por tiempo
pub const MAX_BATCH: u64 = 0x7F; // lote máx. = reintentos de write_sector
pub const BAD_SECTOR_WINDOW: u64 = 0x5000; // 10 MB cerca de un fallo ⇒ lote 1
pub const EXTRA_VERIFY_PASSES: u32 = 3; // pasadas extrañas post-escritura
pub const GRID_CELLS: usize = 50; // barra de estado CLI
pub const PRESCAN_CHUNK: usize = 128; // sub-bloque de aislamiento cerca del problema (64 KiB)
pub const BULK_CHUNK_DEFAULT: usize = 1024; // barrido bulk por defecto (512 KiB)
pub const BULK_WRITE_SECTORS: usize = 256; // unidad de escritura bulk: 256 sectores = 128 KiB
pub const BULK_WRITE_ALIGN: usize = 4096; // alineado que piden los nodos crudos (O_DIRECT)
pub const POLL_SECTORS: u64 = 8192; // cadencia de poll del monitor de salud
pub const UI_TICK: Duration = Duration::from_millis(100); // refresco del panel vivo
/// Cadencia del journal de resistencia: cada cuántos records cerrados se vuelca
/// (1024 records ≈ 24 KiB de append; el coste por vuelco está acotado).
pub const JOURNAL_RECORDS: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunMode {
    Repair,
    Scan,
    /// Relee y reescribe los MISMOS bytes solo en sectores lentos (cualquier
    /// banda) o problemáticos; ilegibles con la semántica de `repair`.
    Refresh,
    Regenerate, // rango completo, incluso sectores sanos
    /// Battery multi-patrón (estilo badblocks): escribe 0x00/0xAA/0x55/0xFF,
    /// releídos y comparados uno a uno, y al final restaura el contenido
    /// original (verificado). Discrimina fallo de lectura, fallo de ESCRITURA
    /// (`W`) y sectores marginales sensibles al patrón (`M`). Con tramos del
    /// mapa (`--import-map`) es quirúrgica: sidecar y registro como `repair`;
    /// en rango completo no respalda lo sano y exige consentimiento explícito
    /// (la puerta vive en el CLI).
    TestWrite,
}

/// Nivel de durabilidad de las escrituras: con qué frecuencia debe
/// descargarse el destino antes de aceptar la siguiente unidad. Orden creciente
/// de garantía.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncLevel {
    /// Sin descargas explícitas: decide el SO (solo si el operador lo pide).
    Off,
    /// Descarga en cada comit de checkpoint y al cierre. Default de los modos
    /// de imagen (rescue/fill). RF-10: SIEMPRE antes de guardar estado/mapfile.
    Checkpoint,
    /// Descarga tras cada escritura en la unidad natural de la fase (sector en
    /// los quirúrgicos sector a sector; bloque en bulk). Default en los modos
    /// sobre medio.
    Every,
    /// Descarga tras cada sector físico, incluso dentro de unidades bulk: la
    /// máxima presión remapeante. Nivel explícito del operador.
    Sector,
}

impl SyncLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "checkpoint" => Some(Self::Checkpoint),
            "every" => Some(Self::Every),
            "sector" => Some(Self::Sector),
            _ => None,
        }
    }
    pub fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Checkpoint => "checkpoint",
            Self::Every => "every",
            Self::Sector => "sector",
        }
    }
}

/// Default de `--sync` por modo: los modos quirúrgicos
/// sobre medio descargan en cada escritura (buscan remapeo observable); Scan no
/// escribe datos. Un valor explícito manda siempre. Los modos de imagen
/// (rescue/fill), gestionados en `rescue`, arrancan en `Checkpoint`.
pub fn resolve_sync(mode: RunMode, flag: Option<SyncLevel>) -> SyncLevel {
    flag.unwrap_or(match mode {
        RunMode::Repair | RunMode::Refresh | RunMode::Regenerate | RunMode::TestWrite => {
            SyncLevel::Every
        }
        RunMode::Scan => SyncLevel::Off,
    })
}

/// ¿Acumular la escritura en bloques? Solo `regenerate`: los modos quirúrgicos
/// siguen sector a sector porque su valor está en la medida. Y jamás con
/// `--sync sector`: ahí la unidad natural es el sector físico, como declara
/// `SyncLevel`.
pub fn bulk_write_enabled(mode: RunMode, sync: SyncLevel) -> bool {
    mode == RunMode::Regenerate && sync != SyncLevel::Sector
}

/// Techo de hebras para el escaneo paralelo (decisión D3): por encima la
/// ganancia colapsa en cualquier sólido rápido y el prefijo común del
/// checkpoint se congela más a menudo.
pub const MAX_JOBS: usize = 4;

/// Resuelve las hebras del `scan` según el medio detectado (RF-5; decisión
/// D3). Pura y testeable; el CLI convierte el `Err` en un rechazo explícito:
/// - Sólido (SSD/NVMe): sin flag → 2; con flag → `min(flag, MAX_JOBS)`
///   (el aviso por recorte lo emite el CLI, que ve el pedido original).
/// - Mecánico o desconocido: mono-hilo SIEMPRE (NF-3: cabezales paralelos
///   son ruido en un disco rotatorio); pedir más se rechaza con motivo claro.
pub fn resolve_jobs(media: MediaKind, flag: Option<usize>) -> Result<usize, String> {
    match flag {
        None => Ok(if media == MediaKind::Ssd { 2 } else { 1 }),
        Some(1) => Ok(1),
        Some(0) => Err("--jobs 0 no tiene sentido (usa 1 para forzar mono-hilo)".into()),
        Some(n) if media == MediaKind::Hdd => Err(format!(
            "--jobs {n} no aplica a un disco mecánico: varias hebras solo disputarían el cabezal (usa --jobs 1)"
        )),
        Some(n) if media != MediaKind::Ssd => Err(format!(
            "--jobs {n} exige medio sólido DETECTADO (SSD/NVMe); con el medio sin confirmar regrow no lo asume (usa --jobs 1)"
        )),
        Some(n) => Ok(n.min(MAX_JOBS)),
    }
}

/// Modo de medio NO rotacional (donde reescribir datos idénticos desgasta sin
/// beneficio y la comparación previa protege).
pub fn media_is_solid(media: MediaKind) -> bool {
    matches!(media, MediaKind::Ssd)
}

/// Default de `--compare`: auto enciende SOLO en
/// `refresh`/`regenerate` sobre medio sólido confirmado. En `repair` escribir
/// es el objetivo; la battery `testwrite` jamás se compara (sus patrones deben
/// escribirse siempre); `scan` y los modos de imagen quedan fuera. Un valor
/// explícito manda siempre.
#[allow(dead_code)]
pub fn resolve_compare(media: MediaKind, mode: RunMode, flag: Option<bool>) -> bool {
    if let Some(f) = flag {
        return f; // un valor explícito manda siempre
    }
    match mode {
        RunMode::Refresh | RunMode::Regenerate => media_is_solid(media),
        RunMode::Repair | RunMode::TestWrite | RunMode::Scan => false,
    }
}

/// Decisión de prescan: `scan` barre bulk por defecto (el barrido es su
/// esencia; `--no-prescan` lo apaga). `repair`/`refresh` conservan el ciclo
/// sector a sector por defecto — su valor está en la medida y la escritura
/// dirigida — y el barrido es opt-in con `--prescan`. `regenerate`/`testwrite`
/// jamás barrean (escriben todo / battery por sector). La pasada quirúrgica
/// con tramos del mapa jamás barre: los tramos YA son la lista corta.
pub fn resolve_prescan(mode: RunMode, flag_on: bool, flag_off: bool, surgical: bool) -> bool {
    if surgical || matches!(mode, RunMode::Regenerate | RunMode::TestWrite) {
        return false;
    }
    if flag_off {
        return false;
    }
    match mode {
        RunMode::Scan => true,
        RunMode::Repair | RunMode::Refresh => flag_on,
        _ => false,
    }
}

/// Decisión de escritura tras comparar (RF-4). La comparación es byte a byte
/// sobre el sector lógico: en 4Kn `write_sector` hace lectura-modificación-
/// escritura del bloque físico completo, así que omitir cuando la ventana
/// lógica coincide no deja ninguna diferencia pendiente en el bloque físico.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCall {
    Write,
    AlreadyGood,
}

pub fn write_decision(existing: &[u8], candidate: &[u8]) -> WriteCall {
    if existing == candidate {
        WriteCall::AlreadyGood
    } else {
        WriteCall::Write
    }
}

/// Umbrales de latencia en ms, estrictamente crecientes :
/// clasifican las lecturas lentas en bandas T1..T4. `bands[3]` es el umbral
/// de retardo (T4) y coincide con `EngineOptions.delay`.
pub const DEFAULT_LATENCY_BANDS: [u64; 4] = [5, 20, 50, DEFAULT_DELAY_MS];

/// Patrones de la battery `TestWrite`, en el orden canónico de las pruebas de
/// superficie: todo-ceros, 0101… (máxima densidad de transiciones), 1010… y
/// todo-unos (peor caso de bias DC).
pub const TEST_PATTERNS: [u8; 4] = [0x00, 0xAA, 0x55, 0xFF];

#[derive(Clone, Debug)]
pub struct EngineOptions {
    pub mode: RunMode,
    pub start: u32,
    pub end: u32, // exclusivo
    pub delay: Duration,
    /// Bandas de latencia . `Some([b1,b2,b3,b4])` clasifica las
    /// lecturas lentas y escribe en el log los flags `T`(T1), `U`(T2), `V`(T3)
    /// y `X` (T4, la peor). `None` conserva la sin clasificación: umbral único
    /// `delay` y los retardos solo se cuentan (sin flag en el log).
    pub bands: Option<[u64; 4]>,
    /// Escribir ceros sobre sectores ilegibles para forzar la reasignación
    /// del firmware (destructivo). Por defecto **false**: el sector ilegible
    /// se registra como malo y no se toca.
    pub allow_data_loss: bool,
    /// Prescan bulk para Scan/Repair/Refresh (los bloques sanos se saltean
    /// sin lectura sector a sector). No aplica a Regenerate: ahí se escribe todo.
    pub prescan: bool,
    /// Tamaño del bloque de barrido bulk en sectores (`prescan`/`scan`).
    /// `None` ⇒ `BULK_CHUNK_DEFAULT`; la degradación cerca del problema usa
    /// siempre sub-bloques de `PRESCAN_CHUNK`. El CLI lo valida en {128..1024}.
    pub bulk: Option<usize>,
    /// Prefetch del barrido bulk: una hebra lectora anticipa el bloque
    /// siguiente por un lector clonado (`SectorSource::reader_clone`) mientras
    /// la pasada pinta y vigila el bloque actual. Default `true`; sin lector
    /// clonado, o con `verify`, el barrido es el bucle secuencial de siempre.
    pub prefetch: bool,
    /// Prescan/medición con verificación directa del firmware (ATA READ
    /// VERIFY, sin transferir contenido por el bus). Donde el medio no la
    /// expone, `SectorSource` degrada automáticamente a lecturas normales.
    pub verify: bool,
    /// Plazo por comando ATA directo antes de dar el intento por caducado.
    pub op_timeout: Duration,
    /// Pasada quirúrgica: tramos `[inicio, fin)` a procesar, ascendentes y
    /// disjuntos, siempre dentro de `[start, end)`. Con `Some(...)` la pasada
    /// visita SOLO esos sectores (los huecos se declaran sanos por un mapa
    /// ajeno) y cada sector visitado se trata como problemático aunque hoy lea
    /// bien: la autoridad sobre qué tocar es el mapa, no el latómetro.
    pub ranges: Option<Vec<(u32, u32)>>,
    /// Nivel de durabilidad de las escrituras. El constructor lo
    /// deja en el default del modo; el CLI lo puede sobreescribir.
    pub sync: SyncLevel,
    /// Comparar antes de escribir (paridad con `-W` de ddrescue):
    /// si el destino ya contiene exactamente estos bytes, se omite la
    /// escritura física y la unidad queda contabilizada como ya-buena.
    /// Default false; `main` lo enciende con `resolve_compare`.
    pub compare: bool,
    /// Hebras del escaneo (RF-5; decisión D3). `run` trabaja siempre con 1; el
    /// CLI decide con `resolve_jobs` y llama a `scan_parallel`. El motor es la
    /// única autoridad sobre el techo (`MAX_JOBS`).
    pub jobs: usize,
    /// Geometría de celdas para una hebra que barre un sub-rango: `(start,
    /// span de celda)` de la barra GLOBAL — la hebra pinta en la cuadrícula
    /// del escaneo y el panel fusiona por severidad. `None` = la cuadrícula es
    /// el propio rango de la pasada (comportamiento habitual de `run`).
    pub grid_anchor: Option<(u32, u64)>,
}

impl EngineOptions {
    pub fn new(mode: RunMode, start: u32, end: u32) -> Self {
        Self {
            mode,
            start,
            end,
            delay: Duration::from_millis(DEFAULT_DELAY_MS),
            bands: Some(DEFAULT_LATENCY_BANDS),
            allow_data_loss: false,
            prescan: false,
            bulk: None,
            prefetch: true,
            verify: false,
            op_timeout: Duration::from_secs(30),
            ranges: None,
            sync: resolve_sync(mode, None),
            compare: false,
            jobs: 1,
            grid_anchor: None,
        }
    }

    /// Fija las bandas y mantiene `delay` en el umbral superior (T4).
    pub fn set_bands(&mut self, bands: Option<[u64; 4]>) {
        if let Some(b) = bands {
            self.delay = Duration::from_millis(b[3]);
        }
        self.bands = bands;
    }
}

/// Banda de latencia: 0 = sano; 1..4 = T1..T4 (latencia
/// estrictamente mayor que el umbral). Con `bands: None` sin clasificación:
/// 4 si supera `delay`, 0 en caso contrario.
pub fn latency_band(elapsed: Duration, delay: Duration, bands: Option<[u64; 4]>) -> u8 {
    match bands {
        None => {
            if elapsed > delay {
                4
            } else {
                0
            }
        }
        Some(b) => {
            let mut k = 0u8;
            for (i, &t) in b.iter().enumerate() {
                if elapsed > Duration::from_millis(t) {
                    k = i as u8 + 1;
                }
            }
            k
        }
    }
}

/// Flag de registro para la banda 1..4: T1→`T`, T2→`U`, T3→`V`,
/// T4→`X` (el canónico de "lento", legible también para lectores históricos).
pub fn band_flag(band: u8) -> Flag {
    match band {
        1 => Flag::T,
        2 => Flag::U,
        3 => Flag::V,
        _ => Flag::X,
    }
}

/// Celda de la barra para una banda (T4 conserva el glifo clásico 'D').
fn band_cell(band: u8) -> Cell {
    match band {
        1 => Cell::Band1,
        2 => Cell::Band2,
        3 => Cell::Band3,
        _ => Cell::Delay,
    }
}

/// Acumula el contador de la banda: T4 suma en `delays` (sin clasificación
/// preservada); T1..T3 en `slow1..slow3`.
fn count_slow(stats: &mut EngineStats, band: u8) {
    match band {
        1 => stats.slow1 += 1,
        2 => stats.slow2 += 1,
        3 => stats.slow3 += 1,
        _ => stats.delays += 1,
    }
}

/// Banda a partir la cual un sector es candidato a reescribirse: `Repair` y
/// `Regenerate` solo T4 (semántica clásica de "retardo"); `Refresh` cualquier
/// banda .
fn problem_band(mode: RunMode) -> u8 {
    match mode {
        RunMode::Refresh => 1,
        _ => 4,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct EngineStats {
    pub scanned: u64, // sectores inspeccionados
    pub bad: u64,     // malos persistentes (B)
    pub recovered: u64, // recuperados por reescritura (R)
    pub delays: u64,  // retardos detectados (banda T4; solo Scan; glifo 'D')
    pub slow1: u64,   // sectores en banda T1 (flag `T`)
    pub slow2: u64,   // sectores en banda T2 (flag `U`)
    pub slow3: u64,   // sectores en banda T3 (flag `V`)
    pub regenerated_ok: u64, // escrituras a sectores sanos (Regenerate)
    pub data_lost: u64, // ilegibles reescritos con ceros (allow_data_loss)
    pub backed_up: u64, // contenidos respaldados antes de reescribir
    pub healthy_skipped: u64, // sectores sanos saltados gracias al prescan
    // Battery `TestWrite`:
    pub tested_ok: u64,   // sectores que pasaron la battery ENTERA (4 patrones + restauración)
    pub marginal: u64,    // sectores marginales: escriben/restauran bien, algún patrón no verifica (M)
    pub write_fail: u64,  // ruta de escritura fallida en la battery (W)
    // Semántica de escritura:
    pub already_good: u64, // unidades omitidas por comparar-antes-de-escribir (RF-4)
    pub sync_writes: u64,  // descargas forzosas realizadas (RF-2/RF-3)
    pub sync_ms: u64,      // ms acumulados en descargas: coste medido, no prometido (RF-6)
}

impl EngineStats {
    /// Suma contador a contador: el reporte de un escaneo paralelo es la unión
    /// de los reportes de sus hebras (todos los contadores cuentan sectores
    /// disjuntos o intentos independientes).
    pub fn merge(&self, other: &EngineStats) -> EngineStats {
        EngineStats {
            scanned: self.scanned + other.scanned,
            bad: self.bad + other.bad,
            recovered: self.recovered + other.recovered,
            delays: self.delays + other.delays,
            slow1: self.slow1 + other.slow1,
            slow2: self.slow2 + other.slow2,
            slow3: self.slow3 + other.slow3,
            regenerated_ok: self.regenerated_ok + other.regenerated_ok,
            data_lost: self.data_lost + other.data_lost,
            backed_up: self.backed_up + other.backed_up,
            healthy_skipped: self.healthy_skipped + other.healthy_skipped,
            tested_ok: self.tested_ok + other.tested_ok,
            marginal: self.marginal + other.marginal,
            write_fail: self.write_fail + other.write_fail,
            already_good: self.already_good + other.already_good,
            sync_writes: self.sync_writes + other.sync_writes,
            sync_ms: self.sync_ms + other.sync_ms,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EngineReport {
    pub records: Vec<Record>, // incluye el par S/L de bordes (si el pase completó)
    pub stats: EngineStats,
    /// El monitor de salud abortó el pase antes de `end`.
    pub aborted: bool,
    /// Último sector procesado (para checkpoint/reanudación).
    pub last_sector: u32,
    /// RF-5: causa de un aborto limpio por fallo de ESCRITURA de
    /// infraestructura (p. ej. la descarga del destino falla). El mapa y el
    /// checkpoint quedan intactos; el CLI sale con código != 0.
    pub error: Option<String>,
}

/// Acción que el monitor de salud impone al motor tras un poll. El poll puede
/// bloquear (p. ej. `TemperatureGuard` duerme hasta que la temperatura baja).
pub enum MonitorAction {
    Continue,
    Abort,
}

#[derive(Clone, Copy, Debug)]
/// Contexto que recibe el monitor en cada poll. (Campos informativos: los
/// monitores actuales no todos los consumen; forman la API del hook.)
#[allow(dead_code)]
pub struct PollInfo {
    pub sector: u32,
    pub stats: EngineStats,
    pub elapsed_ms: u64,
}

pub trait HealthMonitor {
    fn poll(&mut self, info: &PollInfo) -> MonitorAction;
}

/// Hook del journal de resistencia: recibe los records ya cerrados de la pasada.
/// Con nombre propio para que el tipo del campo no resulte ilegible.
pub type JournalHook<'a> = &'a mut dyn FnMut(&[Record]);

/// Hooks opcionales del pase (todos `'a` para tomarlos desde main).
pub struct RunHooks<'a> {
    pub backup: Option<&'a mut dyn SectorBackup>,
    pub monitor: Option<&'a mut dyn HealthMonitor>,
    /// `progress(último_sector_completado, stats_acumuladas)` — usado por el
    /// checkpoint. Se llama cada `POLL_SECTORS` sectores y al terminar.
    pub progress: Option<&'a mut dyn FnMut(u32, &EngineStats)>,
    /// Panel vivo: recibe (barra, contadores, sector actual) en el
    /// tick de UI (cada `UI_TICK` de tiempo, y en cada poll de salud); su
    /// `false` aborta el pase (pausa por ESC). El checkpoint del punto de
    /// pausa lo garantiza la llamada final de `progress`.
    pub ui: Option<&'a mut dyn FnMut(&[Cell; GRID_CELLS], &EngineStats, u32) -> bool>,
    /// Cola de resistencia ante cortes duros: recibe los records ya CERRADOS de
    /// la pasada para volcarlos fuera (el journal). Se llama cada
    /// `JOURNAL_RECORDS` records y al cerrar la pasada. Solo entrega tramos
    /// cerrados: uno abierto aún puede crecer y journalizarlo partiría su
    /// recuento en dos registros que dirían menos de lo medido.
    pub journal: Option<JournalHook<'a>>,
}

impl RunHooks<'_> {
    pub fn empty() -> Self {
        Self {
            backup: None,
            monitor: None,
            progress: None,
            ui: None,
            journal: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProblemKind {
    Unreadable,
    /// Lento, con su banda 1..4 .
    Slow(u8),
}

#[derive(Clone, Debug)]
pub struct PrescanReport {
    /// Problemáticos detectados, ordenados por sector.
    pub problems: Vec<(u32, ProblemKind)>,
    pub scanned: u64,
    pub bulk_chunks: u64,    // bloques leídos bulk sin problema
    pub retried_chunks: u64, // bloques aislados sector a sector
    pub aborted: bool,
    pub last_sector: u32,
}

/// Estado por celda de la barra de 50.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cell {
    Empty, // '░'
    Scan,  // '█' avance (CP437 0xDB)
    Bad,   // 'B'
    Rec,   // 'R'
    Band1, // 'T' lento banda T1  
    Band2, // 'U' banda T2
    Band3, // 'V' banda T3
    Delay, // 'D' banda T4 (retardo clásico)
    WriteFail, // 'W' battery: escritura fallida
    Marginal,  // 'M' battery: sensible al patrón
}

impl Cell {
    pub fn glyph(self) -> char {
        match self {
            Cell::Empty => '\u{2591}', // '░' (sombreado claro; en CP437 es 0xB0, no el signo de grado)
            Cell::Scan => '\u{2588}', // '█' avance (bloque lleno, estilo CP437 0xDB)
            Cell::Bad => 'B',
            Cell::Rec => 'R',
            Cell::Band1 => 'T',
            Cell::Band2 => 'U',
            Cell::Band3 => 'V',
            Cell::Delay => 'D',
            Cell::WriteFail => 'W',
            Cell::Marginal => 'M',
        }
    }
}

fn cell_idx_for(cur: u32, start: u32, cell_span: u64) -> usize {
    (((cur - start) as u64 / cell_span) as usize).min(GRID_CELLS - 1)
}

// ---------------------------------------------------------------- prescan ----

/// Lectura anticipada de un bloque: `(resultado, tiempo-medido-en-el-medio)`.
struct PreRes {
    lba: u64,
    res: std::io::Result<()>,
    elapsed: Duration,
}

/// Hebra de prefetch del barrido bulk (decisión del plan: cronometrar EN el
/// dispositivo). Mantiene UN solo bloque anticipado en vuelo: la pasada pide el
/// bloque siguiente justo antes de pintar y vigilar el actual, y lo consume al
/// llegar a él. El tiempo que decide si un bloque es lento es el de la hebra,
/// no el de consumir el búfer.
///
/// Reglas duras: jamas se pide un bloque cuando la pasada esta en aislamiento
/// sector a sector (ahi el prescan vuelve al bucle secuencial); al salir se
/// cierra el canal y se une la hebra (cero hilos zombis), y una lectura ya
/// lanzada sobre el medio no se puede cancelar: se espera y se descarta.
/// Con `reader_clone() == None` no se crea hebra alguna: el prescan es
/// exactamente el bucle de siempre.
struct PrefetchPipe {
    tx: Option<std::sync::mpsc::Sender<(u64, usize)>>,
    rx: std::sync::mpsc::Receiver<PreRes>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Bloque pedido y todavía no consumido.
    pending: Option<(u64, usize)>,
}

impl PrefetchPipe {
    fn start(mut rd: Box<dyn ChunkReader>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<(u64, usize)>();
        let (wtx, wrx) = std::sync::mpsc::channel::<PreRes>();
        let worker = std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            while let Ok((lba, n)) = rx.recv() {
                buf.resize(n * SECTOR_SIZE, 0);
                let t0 = Instant::now();
                let res = rd.read_at(lba, &mut buf);
                let elapsed = t0.elapsed();
                if wtx.send(PreRes { lba, res, elapsed }).is_err() {
                    break; // la pasada cerró el canal
                }
            }
        });
        Self {
            tx: Some(tx),
            rx: wrx,
            worker: Some(worker),
            pending: None,
        }
    }

    /// Pide anticipar `[lba, lba+n)`. Silencioso si ya hay un bloque en vuelo.
    fn request(&mut self, lba: u64, n: usize) {
        if self.pending.is_some() {
            return;
        }
        if let Some(tx) = self.tx.as_ref() {
            if tx.send((lba, n)).is_ok() {
                self.pending = Some((lba, n));
            }
        }
    }

    /// Resultado anticipado de `[lba, lba+n)` si fue pedido. `None` ⇒ la pasada
    /// lee aquí, como sin prefetch.
    fn take(&mut self, lba: u64, n: usize) -> Option<(std::io::Result<()>, Duration)> {
        if self.pending != Some((lba, n)) {
            return None;
        }
        self.pending = None;
        match self.rx.recv() {
            Ok(r) if r.lba == lba => Some((r.res, r.elapsed)),
            _ => {
                // La hebra murió o trajo otra cosa: se degrada al camino
                // secuencial, jamas se inventa un veredicto.
                self.tx = None;
                None
            }
        }
    }

    /// Descarta lo anticipado (al abortar).
    fn drain(&mut self) {
        if self.pending.take().is_some() {
            let _ = self.rx.recv();
        }
    }

    /// Cierra el canal y une la hebra.
    fn close(&mut self) {
        self.tx = None;
        self.drain();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PrefetchPipe {
    fn drop(&mut self) {
        self.close();
    }
}

/// Intento bulk sobre `n` sectores contiguos, cronometrado EN la lectura de
/// dispositivo (la misma lectura que clasifica; sirve al barrido y al
/// sub-bloque).
fn bulk_read<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    chunk_buf: &mut [u8],
    lba: u64,
    n: usize,
) -> (std::io::Result<()>, Duration) {
    let t0 = Instant::now();
    let res = if opts.verify {
        src.verify_chunk(lba, n, opts.op_timeout)
    } else {
        src.read_chunk(lba, n, &mut chunk_buf[..n * SECTOR_SIZE])
    };
    (res, t0.elapsed())
}

/// Aislamiento sector a sector con medida sobre `[a,b)`: clasifica
/// Unreadable/Slow(banda) y pinta. Si llega ESC deja `rep.aborted` en el
/// sector exacto. En medios con bloque físico mayor que el lógico (4Kn/512e),
/// la relectura de un sector es la lectura del bloque físico completo: si el
/// bloque ya falló en esta pasada, sus sectores restantes se registran
/// `Unreadable` directo sin volver a provocar la misma lectura física muerta
/// (la relectura de un sector exitoso de ese bloque reactiva el intento, que
/// en un medio inestable es la autoridad).
fn isolate_chunk<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    rep: &mut PrescanReport,
    cells: &mut [Cell; GRID_CELLS],
    on_cell: &mut impl FnMut(&[Cell; GRID_CELLS]),
    cell_span: u64,
    range_start: u32,
    a: u32,
    b: u32,
) {
    let mut buf = [0u8; SECTOR_SIZE];
    let phys = src.phys_block();
    let block_reads = phys > SECTOR_SIZE;
    let mut dead_blk: Option<u64> = None;
    for c in a..b {
        // Abortar POR SECTOR dentro del bloque problemático: en medio lento un
        // bloque puede tardar minutos y la comprobación por bloque retrasaría
        // demasiado el Ctrl+C.
        if crate::tui::interrupted() {
            rep.aborted = true;
            rep.last_sector = c.saturating_sub(1);
            return;
        }
        let idx = cell_idx_for(c, range_start, cell_span);
        let blk = (c as u64 * SECTOR_SIZE as u64) / phys as u64;
        if block_reads && dead_blk == Some(blk) {
            // Este sector solo es legible vía su bloque físico, que ya falló
            // en esta pasada: registrarlo sin releer evita N reintentos de la
            // misma lectura física muerta en el disco más delicado.
            rep.problems.push((c, ProblemKind::Unreadable));
            paint(cells, idx, Cell::Bad, on_cell);
            continue;
        }
        let t = Instant::now();
        let read_failed = if opts.verify {
            src.verify_chunk(c as u64, 1, opts.op_timeout).is_err()
        } else {
            src.read_sector(c as u64, &mut buf).is_err()
        };
        let band = latency_band(t.elapsed(), opts.delay, opts.bands);
        if read_failed {
            if block_reads {
                dead_blk = Some(blk);
            }
            rep.problems.push((c, ProblemKind::Unreadable));
            paint(cells, idx, Cell::Bad, on_cell);
        } else {
            if block_reads {
                dead_blk = None; // el bloque relectura bien: medio inestable manda
            }
            if band >= 1 {
                rep.problems.push((c, ProblemKind::Slow(band)));
                paint(cells, idx, band_cell(band), on_cell);
            } else {
                paint_scan(cells, idx, on_cell);
            }
        }
    }
}

/// Lectura bulk por bloques de `opts.bulk` sectores (default 1024). Cada bloque
/// se lee con una sola `read_chunk`; si falla o es lento (supera el retardo, o
/// con bandas activas su media por sector supera el umbral T1) se degrada a
/// sub-bloques de `PRESCAN_CHUNK` (128): SOLO el sub-bloque lento o erróneo se
/// aísla sector a sector para clasificar Unreadable/Slow(banda). Los bloques
/// sanos no se releen: el pase posterior los saltea (`healthy_skipped`).
pub fn prescan<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    hooks: &mut RunHooks<'_>,
    mut on_cell: impl FnMut(&[Cell; GRID_CELLS]),
) -> PrescanReport {
    let (start, end) = (opts.start, opts.end);
    let delay = opts.delay;
    assert!(start < end, "rango vacío");
    // Un bloque se aísla si su tiempo total supera el retardo (T4) o si,
    // con bandas activas, su media por sector es peor que el umbral de T1.
    let chunk_is_slow = |elapsed: Duration, n: usize| -> bool {
        if elapsed > delay {
            return true;
        }
        match opts.bands {
            Some(b) => elapsed > Duration::from_millis(b[0].saturating_mul(n as u64)),
            None => false,
        }
    };
    let span = (end - start) as u64;
    // Geometría de celdas: con `grid_anchor` (hebra de un escaneo paralelo)
    // se pinta en la cuadrícula GLOBAL; si no, la del propio barrido.
    let (paint_start, cell_span) = match opts.grid_anchor {
        Some((g, c)) => (g, c),
        None => (start, (span + GRID_CELLS as u64 - 1) / GRID_CELLS as u64),
    };

    let mut rep = PrescanReport {
        problems: Vec::new(),
        scanned: 0,
        bulk_chunks: 0,
        retried_chunks: 0,
        aborted: false,
        last_sector: start,
    };
    let mut cells = [Cell::Empty; GRID_CELLS];
    let chunk = opts.bulk.unwrap_or(BULK_CHUNK_DEFAULT).max(1);
    let mut chunk_buf = vec![0u8; chunk.max(PRESCAN_CHUNK) * SECTOR_SIZE];
    // Hebra lectora anticipada: solo si el medio expone lectura por offset
    // segura y no hay verificación directa pedida (ATA VERIFY es camino del
    // medio, no de un lector aparte). Sin lector: bucle secuencial de siempre.
    let mut pipe = if opts.prefetch && !opts.verify {
        src.reader_clone().map(PrefetchPipe::start)
    } else {
        None
    };
    let t_start = Instant::now();
    let mut since_poll: u64 = 0;
    let mut last_ui = Instant::now();
    let mut last_flush = Instant::now();

    let mut cur = start;
    while cur < end {
        // Ctrl+C/kill: abortar al cerrar bloque (no esperar al bloque entero).
        if crate::tui::interrupted() {
            rep.aborted = true;
            rep.last_sector = cur.saturating_sub(1);
            break;
        }
        let n = chunk.min((end - cur) as usize);
        // Bloque anticipado por la hebra ⇒ su veredicto y su tiempo (medido en
        // el medio); si no lo hay, se lee aquí con el búfer local.
        let (bulk_res, bulk_el) = match pipe.as_mut().and_then(|p| p.take(cur as u64, n)) {
            Some(v) => v,
            None => bulk_read(src, opts, &mut chunk_buf, cur as u64, n),
        };
        let bulk_slow = chunk_is_slow(bulk_el, n);

        if bulk_res.is_ok() && !bulk_slow {
            rep.bulk_chunks += 1;
            // Anticipa el bloque siguiente ANTES de pintar y vigilar este: así
            // la hebra lectora trabaja mientras la pasada trabaja el actual.
            let next = cur + n as u32;
            if next < end {
                if let Some(p) = pipe.as_mut() {
                    p.request(next as u64, chunk.min((end - next) as usize));
                }
            }
            for c in cur..cur + n as u32 {
                paint_scan(&mut cells, cell_idx_for(c, paint_start, cell_span), &mut on_cell);
            }
        } else {
            // Degradación en dos niveles (D-b): el bloque grande se corta en
            // sub-bloques de PRESCAN_CHUNK y solo el sub-bloque lento o erróneo
            // se aísla sector a sector. Un chunk ya pequeño se aísla directo,
            // sin reintentar el mismo intento fallido.
            rep.retried_chunks += 1;
            if let Some(p) = pipe.as_mut() {
                p.drain();
            }
            let block_end = cur + n as u32;
            if n <= PRESCAN_CHUNK {
                isolate_chunk(
                    src, opts, &mut rep, &mut cells, &mut on_cell, cell_span, paint_start, cur, block_end,
                );
            } else {
                let mut sub = cur;
                while sub < block_end {
                    if crate::tui::interrupted() {
                        rep.aborted = true;
                        rep.last_sector = sub.saturating_sub(1);
                        break;
                    }
                    let m = PRESCAN_CHUNK.min((block_end - sub) as usize);
                    let (sres, sel) = bulk_read(src, opts, &mut chunk_buf, sub as u64, m);
                    if sres.is_ok() && !chunk_is_slow(sel, m) {
                        rep.bulk_chunks += 1;
                        for c in sub..sub + m as u32 {
                            paint_scan(&mut cells, cell_idx_for(c, paint_start, cell_span), &mut on_cell);
                        }
                    } else {
                        isolate_chunk(
                            src,
                            opts,
                            &mut rep,
                            &mut cells,
                            &mut on_cell,
                            cell_span,
                            paint_start,
                            sub,
                            sub + m as u32,
                        );
                    }
                    if rep.aborted {
                        break;
                    }
                    sub += m as u32;
                }
            }
            if rep.aborted {
                break;
            }
        }

        if rep.aborted {
            break;
        }
        rep.scanned += n as u64;
        rep.last_sector = cur + n as u32 - 1;
        // Panel vivo durante el prescan: refresco por bloque cuando
        // ha pasado UI_TICK; su false aborta igual que el monitor.
        if hooks.ui.is_some() && last_ui.elapsed() >= UI_TICK {
            last_ui = Instant::now();
            let est = EngineStats {
                scanned: rep.scanned,
               ..Default::default()
            };
            if !hooks.ui.as_mut().unwrap()(&cells, &est, rep.last_sector) {
                rep.aborted = true;
                break;
            }
        }
        since_poll += n as u64;
        // Monitor + checkpoint también POR TIEMPO: un clúster malo puede hacer
        // que un poll de 8192 sectores tarde horas; ni la temperatura vigilada
        // ni el progreso guardado pueden envejecer tanto.
        if since_poll >= POLL_SECTORS || last_flush.elapsed() >= Duration::from_secs(PROGRESS_FLUSH_SECS)
        {
            since_poll = 0;
            last_flush = Instant::now();
            let stats = EngineStats {
                scanned: rep.scanned,
               ..Default::default()
            };
            if let Some(f) = hooks.progress.as_mut() {
                // Checkpoint vivo durante el prescan: si se interrumpe el
                // proceso (corte de luz, kill duro), el reanudado no rehace
                // todo el barrido bulk ya hecho.
                f(rep.last_sector, &stats);
            }
            if let Some(m) = hooks.monitor.as_mut() {
                if matches!(
                    m.poll(&PollInfo {
                        sector: rep.last_sector,
                        stats,
                        elapsed_ms: t_start.elapsed().as_millis() as u64,
                    }),
                    MonitorAction::Abort
                ) {
                    rep.aborted = true;
                    break;
                }
            }
        }
        cur += n as u32;
    }
    if let Some(p) = pipe.as_mut() {
        p.close(); // cero hilos zombis: se cierra el canal y se une la hebra
    }
    rep
}

// ------------------------------------------------------------------ run ------

/// Ejecuta el ciclo por sector sobre `src` en [start, end) aplicando `hooks`.
/// `on_cell` recibe la barra completa tras cada pincelada (UI/CLI).
pub fn run<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    mut hooks: RunHooks<'_>,
    mut on_cell: impl FnMut(&[Cell; GRID_CELLS]),
) -> EngineReport {
    assert!(opts.start < opts.end, "rango vacío");
    if let Some(rs) = &opts.ranges {
        // Los tramos del mapa deben venir ordenados, disjuntos y dentro del
        // rango de la pasada (así lo garantiza quien los construye).
        let mut prev_end = opts.start;
        for &(a, b) in rs {
            assert!(a < b, "tramo vacío en la lista del mapa");
            assert!(
                a >= prev_end && b <= opts.end,
                "tramos del mapa fuera de rango, solapados o desordenados"
            );
            prev_end = b;
        }
    }
    let span = (opts.end - opts.start) as u64;
    // Cuadrícula de celdas: por defecto el rango de la pasada; con
    // `grid_anchor` (hebra de escaneo paralelo) se pinta en la barra GLOBAL.
    let (grid_start, cell_span) = match opts.grid_anchor {
        Some((g, c)) => (g, c),
        None => (opts.start, (span + GRID_CELLS as u64 - 1) / GRID_CELLS as u64),
    };

    let mut cells = [Cell::Empty; GRID_CELLS];
    let mut stats = EngineStats::default();
    let mut records: Vec<Record> = Vec::new();
    // Cola de resistencia: los records CERRADOS se vuelcan al journal por
    // volumen (cada `JOURNAL_RECORDS`) y todo lo cerrado al cerrar la pasada.
    // El hook sale de `hooks` para no pelear con los demás préstamos del pase.
    let mut journal: Option<JournalHook<'_>> = hooks.journal.take();
    let mut journaled = 0usize;
    let mut runs = RunBuilder::default();
    let mut buf = [0u8; SECTOR_SIZE];
    let mut last_bad: i64 = -1; // sector del último fallo (ventana de lote)
    let mut aborted = false;
    // RF-5: causa de aborto limpio por fallo de escritura de
    // infraestructura (descarga del destino). Distinto de los fallos de medio,
    // que son DATOS (flags B/W) y no abortan la pasada.
    let mut run_error: Option<String> = None;
    let mut last_done = opts.start;
    let mut since_poll: u64 = 0;
    let mut last_ui = Instant::now();
    let mut last_flush = Instant::now();

    // Escritura bulk (solo `regenerate`: los quirúrgicos miden sector a
    // sector). El búfer acumula la corrida y `bulk_commit_boundary` manda: el
    // checkpoint jamás declara un sector que aún no está volcado.
    let bulk_on = bulk_write_enabled(opts.mode, opts.sync);
    let mut bulk = BulkWriter::new();
    let mut bulk_prob: Vec<bool> = Vec::new(); // problemático por sector encolado

    // Par S/L de bordes: 0=S1 … fin=L1 (L se omite si el pase se aborta).
    records.push(Record {
        sector: opts.start,
        flag: Flag::S,
        run: 1,
    });

    // Prescan opcional (Scan/Repair/Refresh): lista corta de problemáticos.
    // `prescan` solo usa `hooks.monitor` (no respalda ni reporta progreso),
    // así que se le presta el propio `hooks` y el préstamo termina aquí.
    // Con tramos del mapa NO se prescanea: los tramos YA son la lista corta,
    // y barrer el rango completo contradice el bisturí (no releer lo sano).
    let pre = if opts.prescan
        && opts.mode != RunMode::Regenerate
        && opts.mode != RunMode::TestWrite
        && opts.ranges.is_none()
    {
        Some(prescan(src, opts, &mut hooks, &mut on_cell))
    } else {
        None
    };

    if let Some(pre) = pre {
        stats.scanned = pre.scanned;
        stats.healthy_skipped = pre.scanned - pre.problems.len() as u64;
        last_done = pre.last_sector;
        if pre.aborted {
            aborted = true;
        }
        // Ruta corta: solo los problemáticos pasan por el ciclo.
        for (cur_u32, kind) in &pre.problems {
            journal_tick(&mut journal, &runs, &mut journaled);
            if crate::tui::interrupted() {
                aborted = true;
                break;
            }
            let cur_u32 = *cur_u32;
            let cell_idx = cell_idx_for(cur_u32, grid_start, cell_span);
            match opts.mode {
                RunMode::Scan => {
                    if matches!(kind, ProblemKind::Unreadable) {
                        stats.bad += 1;
                        runs.push(cur_u32, Flag::B);
                        paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                    } else {
                        // Lento con banda: contador por banda y, con
                        // bandas activas, flag T/U/V/X en el log.
                        let band = match kind {
                            ProblemKind::Slow(b) => *b,
                            _ => 4,
                        };
                        count_slow(&mut stats, band);
                        if opts.bands.is_some() {
                            runs.push(cur_u32, band_flag(band));
                        }
                        paint(&mut cells, cell_idx, band_cell(band), &mut on_cell);
                    }
                }
                RunMode::Repair | RunMode::Refresh => {
                    let read_failed = matches!(kind, ProblemKind::Unreadable);
                    let band = match kind {
                        ProblemKind::Slow(b) => *b,
                        _ => 4,
                    };
                    if !read_failed && band < problem_band(opts.mode) {
                        // Bands T1..T3 en Repair: lentos pero no objetivo de
                        // reescritura (Refresh sí los refresca): solo se pintan.
                        paint(&mut cells, cell_idx, band_cell(band), &mut on_cell);
                        last_done = cur_u32;
                        continue;
                    }
                    if read_failed && !opts.allow_data_loss {
                        // Default seguro: no se escribe sobre un ilegible sin permiso.
                        stats.bad += 1;
                        runs.push(cur_u32, Flag::B);
                        last_bad = cur_u32 as i64;
                        paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                        last_done = cur_u32;
                        continue;
                    }
                    if read_failed {
                        // allow_data_loss: write-back con ceros (destructivo).
                        stats.data_lost += 1;
                        buf = [0u8; SECTOR_SIZE];
                    } else if src.read_sector(cur_u32 as u64, &mut buf).is_err() {
                        // Se volvió ilegible entre el prescan y el ciclo.
                        stats.bad += 1;
                        runs.push(cur_u32, Flag::B);
                        last_bad = cur_u32 as i64;
                        paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                        last_done = cur_u32;
                        continue;
                    }
                    // Respaldo preventivo ANTES de reescribir.
                    if !backup_or_skip(
                        &mut hooks,
                        &mut buf,
                        cur_u32,
                        cell_idx,
                        &mut cells,
                        &mut runs,
                        &mut last_bad,
                        &mut stats,
                        &mut on_cell,
                        true,
                    ) {
                        last_done = cur_u32;
                        continue;
                    }
                    if !write_verify(src, opts, &mut buf, cur_u32, cell_idx, &mut cells, &mut runs, &mut last_bad, &mut stats, &mut on_cell, true, &mut run_error) {
                        last_done = cur_u32;
                        continue;
                    }
                }
                RunMode::Regenerate | RunMode::TestWrite => unreachable!(),
            }
            last_done = cur_u32;
        }
        if !aborted {
            // Las celdas sanas ya se pintaron '█' durante el prescan;
            // completar por si el rango quedó a medias.
            for idx in 0..GRID_CELLS {
                if cells[idx] == Cell::Empty {
                    cells[idx] = Cell::Scan;
                }
            }
            on_cell(&cells);
        }
    } else {
        // Ruta sector a sector (sin prescan). Con tramos del mapa (bisturí)
        // solo se visitan esos tramos: los huecos entre ellos se dan por sanos
        // gracias al mapa ajeno y ni se leen.
        let sparse = opts.ranges.as_ref();
        let iter: Box<dyn Iterator<Item = u32>> = match sparse {
            Some(rs) => Box::new(rs.iter().flat_map(|&(a, b)| a..b)),
            None => Box::new(opts.start..opts.end),
        };
        for cur_u32 in iter {
            journal_tick(&mut journal, &runs, &mut journaled);
            if crate::tui::interrupted() {
                aborted = true;
                break;
            }
            let cur = cur_u32 as u64;
            let cell_idx = cell_idx_for(cur_u32, grid_start, cell_span);
            stats.scanned += 1;

            // 1) Lectura tolerante con medida de tiempo (banda incluida).
            let t0 = Instant::now();
            let read_res = src.read_sector(cur, &mut buf);
            let band = latency_band(t0.elapsed(), opts.delay, opts.bands);
            let read_failed = read_res.is_err();
            if read_failed {
                buf = [0u8; SECTOR_SIZE];
            }

            match opts.mode {
                RunMode::Scan => {
                    // Scan NO escribe: solo detecta.
                    if read_failed {
                        stats.bad += 1;
                        runs.push(cur_u32, Flag::B);
                        last_bad = cur as i64;
                        paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                    } else if band >= 1 {
                        // Lento: contador por banda y barra; con bandas activas
                        // escribe el flag T/U/V/X (sin bandas el
                        // retardo solo cuenta, sin flag).
                        count_slow(&mut stats, band);
                        if opts.bands.is_some() {
                            runs.push(cur_u32, band_flag(band));
                        }
                        paint(&mut cells, cell_idx, band_cell(band), &mut on_cell);
                    } else {
                        paint_scan(&mut cells, cell_idx, &mut on_cell);
                    }
                }
                RunMode::Repair | RunMode::Refresh | RunMode::Regenerate => {
                    // Candidato a reescribir: problemático, o todo el rango
                    // en Regenerate. Sanos en Repair/Refresh: se omiten (sin
                    // registro). Refresh considera problemática cualquier banda;
                    // Repair solo T4 (retardo clásico).
                    let problematic =
                        read_failed || band >= problem_band(opts.mode) || sparse.is_some();
                    let must_write = opts.mode == RunMode::Regenerate || problematic;
                    if must_write {
                        if read_failed && !opts.allow_data_loss {
                            // Default seguro: un ilegible no tiene contenido
                            // legible y no se escribe sobre él sin permiso.
                            stats.bad += 1;
                            runs.push(cur_u32, Flag::B);
                            last_bad = cur as i64;
                            paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                            poll_and_progress(
                                src,
                                opts,
                                &mut hooks,
                                &mut since_poll,
                                &mut last_done,
                                cur_u32,
                                bulk_commit_boundary(&bulk, cur_u32),
                                &mut stats,
                                &mut aborted,
                                &mut run_error,
                                &cells,
                                &mut last_ui,
                                &mut last_flush,
                            );
                            if aborted {
                                break;
                            }
                            continue;
                        }
                        if read_failed {
                            // allow_data_loss: ceros para forzar reasignación.
                            stats.data_lost += 1;
                        }
                        // Respaldo preventivo (solo problemáticos legibles).
                        if !backup_or_skip(
                            &mut hooks,
                            &mut buf,
                            cur_u32,
                            cell_idx,
                            &mut cells,
                            &mut runs,
                            &mut last_bad,
                            &mut stats,
                            &mut on_cell,
                            problematic,
                        ) {
                            poll_and_progress(
                                src,
                                opts,
                                &mut hooks,
                                &mut since_poll,
                                &mut last_done,
                                cur_u32,
                                bulk_commit_boundary(&bulk, cur_u32),
                                &mut stats,
                                &mut aborted,
                                &mut run_error,
                                &cells,
                                &mut last_ui,
                                &mut last_flush,
                            );
                            if aborted {
                                break;
                            }
                            continue;
                        }
                        if bulk_on {
                            // Comparar antes de encolar (semántica idéntica a la
                            // ruta sector a sector: destino idéntico ⇒ ya-buena).
                            if opts.compare {
                                let mut old = [0u8; SECTOR_SIZE];
                                if src.read_sector(cur, &mut old).is_ok()
                                    && write_decision(&old, &buf) == WriteCall::AlreadyGood
                                {
                                    stats.already_good += 1;
                                    paint(&mut cells, cell_idx, Cell::Scan, &mut on_cell);
                                    poll_and_progress(
                                        src,
                                        opts,
                                        &mut hooks,
                                        &mut since_poll,
                                        &mut last_done,
                                        cur_u32,
                                        bulk_commit_boundary(&bulk, cur_u32),
                                        &mut stats,
                                        &mut aborted,
                                        &mut run_error,
                                        &cells,
                                        &mut last_ui,
                                        &mut last_flush,
                                    );
                                    if aborted {
                                        break;
                                    }
                                    continue;
                                }
                            }
                            // Encolar; volcar si el bloque está lleno o la corrida
                            // se cortó, y reintentar el push tras el vuelco.
                            while !bulk.push(cur, &buf) {
                                bulk_flush(
                                    src,
                                    opts,
                                    cell_span,
                                    &mut bulk,
                                    &bulk_prob,
                                    &mut cells,
                                    &mut runs,
                                    &mut last_bad,
                                    &mut stats,
                                    &mut on_cell,
                                    &mut run_error,
                                );
                                bulk_prob.clear();
                            }
                            bulk_prob.push(problematic);
                        } else if !write_verify(
                            src,
                            opts,
                            &mut buf,
                            cur_u32,
                            cell_idx,
                            &mut cells,
                            &mut runs,
                            &mut last_bad,
                            &mut stats,
                            &mut on_cell,
                            problematic,
                            &mut run_error,
                        ) {
                            // Sector malo: registrado; el progreso se reporta al
                            // final del sector más abajo.
                        }
                    } else {
                        // No es objetivo de reescritura: si es lento se pinta
                        // su banda en la barra (coherente con la ruta prescan).
                        if band >= 1 {
                            paint(&mut cells, cell_idx, band_cell(band), &mut on_cell);
                        } else {
                            paint_scan(&mut cells, cell_idx, &mut on_cell);
                        }
                    }
                }
                RunMode::TestWrite => {
                    // Battery multi-patrón. Los ilegibles siguen la puerta
                    // clásica: sin `allow_data_loss` no se escriben.
                    if read_failed && !opts.allow_data_loss {
                        stats.bad += 1;
                        runs.push(cur_u32, Flag::B);
                        last_bad = cur as i64;
                        paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                    } else {
                        if read_failed {
                            // La battery sobre un ilegible destruye lo que
                            // hubiera: solo entra con permiso explícito.
                            stats.data_lost += 1;
                        }
                        // Quirúrgica (tramos del mapa): se respalda cuando hay
                        // sidecar configurado (`--backup`), igual que `repair`.
                        // `backup_or_skip` respalda solo si el hook existe: en
                        // rango completo sin sidecar no se duplica el disco.
                        let backed = read_failed
                            || backup_or_skip(
                                &mut hooks,
                                &mut buf,
                                cur_u32,
                                cell_idx,
                                &mut cells,
                                &mut runs,
                                &mut last_bad,
                                &mut stats,
                                &mut on_cell,
                                true,
                            );
                        if backed {
                            // 1) Battery: patrón → escritura → relectura →
                            //    comparación byte a byte, cronometrada (una
                            //    escritura por patrón: los reintentos de
                            //    conjunto los da el mapa con +1 intento).
                            let mut passed = 0u32;
                            let mut write_error = false;
                            let mut wrote_unit = false;
                            for &p in TEST_PATTERNS.iter() {
                                let pat = [p; SECTOR_SIZE];
                                let mut vbuf = [0u8; SECTOR_SIZE];
                                let t0 = Instant::now();
                                if src.write_sector(cur, &pat).is_err() {
                                    write_error = true;
                                    continue;
                                }
                                wrote_unit = true;
                                let ok = src.read_sector(cur, &mut vbuf).is_ok() && vbuf[..] == pat[..];
                                let band = latency_band(t0.elapsed(), opts.delay, opts.bands);
                                if band >= 1 {
                                    count_slow(&mut stats, band);
                                }
                                if ok {
                                    passed += 1;
                                }
                            }
                            // 2) Restaurar el contenido original y verificarlo.
                            let restore_ok = if read_failed {
                                true // no había contenido que restaurar
                            } else {
                                let wrote_restore = src.write_sector(cur, &buf).is_ok();
                                wrote_unit |= wrote_restore;
                                wrote_restore && {
                                    let mut vbuf = [0u8; SECTOR_SIZE];
                                    src.read_sector(cur, &mut vbuf).is_ok()
                                        && vbuf[..] == buf[..]
                                }
                            };
                            // 3) Veredicto.
                            let all_ok = passed == TEST_PATTERNS.len() as u32;
                            if all_ok && restore_ok {
                                stats.tested_ok += 1;
                                if sparse.is_some() {
                                    stats.recovered += 1;
                                    runs.push(cur_u32, Flag::R);
                                    paint(&mut cells, cell_idx, Cell::Rec, &mut on_cell);
                                } else {
                                    paint_scan(&mut cells, cell_idx, &mut on_cell);
                                }
                            } else if write_error {
                                // La ESCRITURA misma falló (al menos un
                                // patrón): ruta de escritura defectuosa.
                                stats.write_fail += 1;
                                runs.push(cur_u32, Flag::W);
                                last_bad = cur as i64;
                                paint(&mut cells, cell_idx, Cell::WriteFail, &mut on_cell);
                            } else if !restore_ok
                                || (read_failed && passed < TEST_PATTERNS.len() as u32)
                            {
                                // Escribió pero no pudo dejar verificado el
                                // contenido original, o era ilegible y ni
                                // siquiera relectura lo que escribimos: malo, y
                                // en rango completo sin sidecar además es
                                // pérdida de dato.
                                stats.bad += 1;
                                if sparse.is_none() && !read_failed {
                                    stats.data_lost += 1;
                                }
                                runs.push(cur_u32, Flag::B);
                                last_bad = cur as i64;
                                paint(&mut cells, cell_idx, Cell::Bad, &mut on_cell);
                            } else {
                                // Escribe y restaura bien, pero algún patrón
                                // no verifica: sector sensible al contenido
                                // (sano con SUS datos, sospechoso con otros).
                                stats.marginal += 1;
                                runs.push(cur_u32, Flag::M);
                                last_bad = cur as i64;
                                paint(&mut cells, cell_idx, Cell::Marginal, &mut on_cell);
                            }
                            // RF-2: en la battery la unidad es el sector entero
                            // (los 4 patrones + restauración YA son la presión
                            // máxima por sector): una descarga al cerrar la
                            // unidad, tanto en Every como en Sector.
                            if wrote_unit
                                && matches!(opts.sync, SyncLevel::Every | SyncLevel::Sector)
                            {
                                if let Err(e) = sync_now(src, false, &mut stats) {
                                    run_error = Some(format!("fallo de descarga (fsync) en la battery: {e}"));
                                }
                            }
                        }
                    }
                }
            }
            poll_and_progress(
                src,
                opts,
                &mut hooks,
                &mut since_poll,
                &mut last_done,
                cur_u32,
                bulk_commit_boundary(&bulk, cur_u32),
                &mut stats,
                &mut aborted,
                &mut run_error,
                &cells,
                &mut last_ui,
                &mut last_flush,
            );
            if aborted {
                break;
            }
        }
        if sparse.is_some() {
            // Celdas que ningún tramo tocó: el mapa las declara sanas.
            if !aborted {
                for idx in 0..GRID_CELLS {
                    if cells[idx] == Cell::Empty {
                        cells[idx] = Cell::Scan;
                    }
                }
                on_cell(&cells);
            }
            // Los huecos entre tramos son sectores saltados gracias al mapa.
            // (Si el pase se abortó no se sabe cuántos: se deja en 0.)
            if !aborted {
                let touched: u64 = sparse.iter().map(|rs| {
                    rs.iter().map(|&(a, b)| (b - a) as u64).sum::<u64>()
                }).sum();
                stats.healthy_skipped = span - touched;
            }
        }

        // Cola bulk: volcar el último bloque antes del commit final (una
        // pasada ya caída no va a declarar como comitado lo que no vuelque).
        // Un pase abortado descarta lo pendiente: el resume lo rehará.
        if bulk_on && !aborted && run_error.is_none() && !bulk.is_empty() {
            let flushed_to = (bulk.start().unwrap() + bulk.len() as u64 - 1) as u32;
            bulk_flush(
                src,
                opts,
                cell_span,
                &mut bulk,
                &bulk_prob,
                &mut cells,
                &mut runs,
                &mut last_bad,
                &mut stats,
                &mut on_cell,
                &mut run_error,
            );
            bulk_prob.clear();
            if last_done < flushed_to {
                last_done = flushed_to;
            }
        }
    }

    // RF-1: cierre limpio con la máxima durabilidad del destino
    // (fichero: fsync + F_FULLFSYNC; nodo crudo: fsync — sonda de laboratorio). Con
    // `--sync off` el operador renunció explícitamente a las descargas.
    if !aborted && run_error.is_none() && opts.sync != SyncLevel::Off {
        if let Err(e) = sync_now(src, true, &mut stats) {
            run_error = Some(format!("fallo de descarga final: {e}"));
        }
    }

    // El cierre de la pasada vuelca AL journal antes de armar el reporte: si el
    // corte duro cae entre aquí y la escritura del `.LOG`, nada se pierde —
    // incluido el último tramo, que solo se cierra al terminar.
    let closed = runs.finish();
    journal_flush_all(&mut journal, &closed, &mut journaled);
    records.extend(closed);
    if !aborted && run_error.is_none() {
        records.push(Record {
            sector: opts.end - 1,
            flag: Flag::L,
            run: 1,
        });
    }
    records.sort_by_key(|r| (r.sector, r.flag.char()));

    // Con caída de infraestructura NO se comita el checkpoint final: el
    // estado queda en el último punto realmente descargado (RF-5 + RF-10).
    // Frontera bulk: un bloque sin volcar (pase abortado) congela el checkpoint
    // en su primer sector − 1; una corrida pendiente que alcanza el sector 0
    // no deja prefijo comitable (ningún resume debe saltarse sectores).
    let final_commit = match bulk.start() {
        Some(0) => None,
        Some(l0) => Some((l0 - 1) as u32),
        None => Some(last_done),
    };
    if run_error.is_none() {
        if let (Some(b), Some(f)) = (final_commit, hooks.progress.as_mut()) {
            f(b, &stats);
        }
    }

    EngineReport {
        records,
        stats,
        aborted,
        last_sector: last_done,
        error: run_error,
    }
}

/// Respalda el contenido legible ANTES de reescribir. Devuelve false (y
/// marca B) si el respaldo falla: sin respaldo no se escribe.
/// `problematic` controla si el respaldo aplica: solo los problemáticos se
/// respaldan (los sanos no, para no duplicar el disco entero en Regenerate).
fn backup_or_skip(
    hooks: &mut RunHooks<'_>,
    buf: &mut [u8; SECTOR_SIZE],
    cur_u32: u32,
    cell_idx: usize,
    cells: &mut [Cell; GRID_CELLS],
    runs: &mut RunBuilder,
    last_bad: &mut i64,
    stats: &mut EngineStats,
    on_cell: &mut impl FnMut(&[Cell; GRID_CELLS]),
    problematic: bool,
) -> bool {
    if problematic {
        if let Some(bk) = hooks.backup.as_mut() {
            if bk.put(cur_u32 as u64, buf).is_err() {
                stats.bad += 1;
                runs.push(cur_u32, Flag::B);
                *last_bad = cur_u32 as i64;
                paint(cells, cell_idx, Cell::Bad, on_cell);
                return false;
            }
            stats.backed_up += 1;
        }
    }
    true
}

/// Descarga el destino y contabiliza su coste REAL (RF-6: impacto medido,
/// no prometido). `full=true` pide la máxima garantía del destino (cierre).
fn sync_now<S: SectorSource + ?Sized>(
    src: &mut S,
    full: bool,
    stats: &mut EngineStats,
) -> std::io::Result<()> {
    let t = Instant::now();
    src.sync_to_media(full)?;
    stats.sync_writes += 1;
    stats.sync_ms += t.elapsed().as_millis() as u64;
    Ok(())
}

/// Lotes de escritura + verificación (1 lectura + 3 pasadas extra).
/// Devuelve false si el sector quedó malo (B registrado).
fn write_verify<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    buf: &mut [u8; SECTOR_SIZE],
    cur_u32: u32,
    cell_idx: usize,
    cells: &mut [Cell; GRID_CELLS],
    runs: &mut RunBuilder,
    last_bad: &mut i64,
    stats: &mut EngineStats,
    on_cell: &mut impl FnMut(&[Cell; GRID_CELLS]),
    problematic: bool,
    error: &mut Option<String>,
) -> bool {
    // 2) Lote = reintentos de escritura.
    let cur = cur_u32 as u64;

    // RF-4: comparar antes de escribir. Si el destino ya contiene
    // exactamente estos bytes, se omite la escritura física: la unidad queda
    // contabilizada como ya-buena, sin fingir escritura ni registro.
    if opts.compare {
        let mut old = [0u8; SECTOR_SIZE];
        if src.read_sector(cur, &mut old).is_ok()
            && write_decision(&old, buf) == WriteCall::AlreadyGood
        {
            stats.already_good += 1;
            paint(cells, cell_idx, Cell::Scan, on_cell);
            return true;
        }
    }

    let mut batch = MAX_BATCH.min(opts.end as u64 - cur);
    if *last_bad >= 0 && (cur - *last_bad as u64) < BAD_SECTOR_WINDOW {
        batch = 1;
    }
    if opts.mode == RunMode::Regenerate {
        batch = 1;
    }

    let mut write_ok = false;
    let mut wrote = false;
    for _ in 0..batch.max(1) {
        if src.write_sector(cur, buf).is_ok() {
            write_ok = true;
            wrote = true;
            // RF-2 (nivel Sector): descargar tras cada escritura física, antes
            // de releer: la verificación ve datos ya descargados en el medio.
            if opts.sync == SyncLevel::Sector {
                if let Err(e) = sync_now(src, false, stats) {
                    *error = Some(format!("fallo de descarga (fsync) en el destino: {e}"));
                }
            }
            break;
        }
    }
    if !problematic {
        stats.regenerated_ok += 1;
    }

    // 3) Verificación: 1 lectura + 3 pasadas extra (la última solo exige
    // legibilidad, no rapidez).
    let mut verified = false;
    if write_ok {
        let mut vbuf = [0u8; SECTOR_SIZE];
        for pass in 0..=EXTRA_VERIFY_PASSES {
            let t = Instant::now();
            let ok = src.read_sector(cur, &mut vbuf).is_ok();
            if !ok {
                verified = false;
                break;
            }
            verified = pass == EXTRA_VERIFY_PASSES || t.elapsed() <= opts.delay;
        }
    }

    // RF-2 (nivel Every): una descarga por unidad, al cerrarse, tras la
    // verificación (la garantía se aplica a lo que la verificación certificó).
    if wrote && opts.sync == SyncLevel::Every {
        if let Err(e) = sync_now(src, false, stats) {
            *error = Some(format!("fallo de descarga (fsync) en el destino: {e}"));
        }
    }

    // 4) Veredicto + barra.
    if verified {
        if problematic {
            stats.recovered += 1;
            runs.push(cur_u32, Flag::R);
            paint(cells, cell_idx, Cell::Rec, on_cell);
        }
        // Sanos regenerados (Regenerate): solo contador, SIN registro.
        true
    } else {
        stats.bad += 1;
        runs.push(cur_u32, Flag::B);
        *last_bad = cur as i64;
        paint(cells, cell_idx, Cell::Bad, on_cell);
        false
    }
}

/// Vuelca el bloque acumulado por el escritor bulk. Si el vuelco bulk falla,
/// ese bloque se rehace sector a sector con la semántica de `write_verify`
/// (reintentos, ventana, descarga por unidad): lo ya volcado en otros bloques
/// NO se deshace y el bloque fallido se reintenta con los mismos contenidos
/// (reescritura idéntica: aditiva, jamás ciega). La verificación de relectura
/// queda sector a sector en ambos caminos, con las mismas pasadas y medida de
/// retardo que la ruta clásica.
fn bulk_flush<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    cell_span: u64,
    bulk: &mut BulkWriter,
    prob: &[bool],
    cells: &mut [Cell; GRID_CELLS],
    runs: &mut RunBuilder,
    last_bad: &mut i64,
    stats: &mut EngineStats,
    on_cell: &mut impl FnMut(&[Cell; GRID_CELLS]),
    error: &mut Option<String>,
) {
    let (l0, n) = match (bulk.start(), bulk.len()) {
        (Some(l0), n) if n > 0 => (l0, n),
        _ => return,
    };
    let grid_start = opts.grid_anchor.map(|(g, _)| g).unwrap_or(opts.start);
    let data = bulk.bytes();
    if src.write_chunk(l0, n, data).is_ok() {
        for i in 0..n {
            let cur_u32 = (l0 + i as u64) as u32;
            let cell_idx = cell_idx_for(cur_u32, grid_start, cell_span);
            let problematic = prob.get(i).copied().unwrap_or(false);
            if !problematic {
                stats.regenerated_ok += 1;
            }
            // Verificación: 1 lectura + 3 pasadas extra (la última solo exige
            // legibilidad, no rapidez) — sector a sector, como siempre.
            let mut vbuf = [0u8; SECTOR_SIZE];
            let mut verified = false;
            for pass in 0..=EXTRA_VERIFY_PASSES {
                let t = Instant::now();
                let ok = src.read_sector(l0 + i as u64, &mut vbuf).is_ok();
                if !ok {
                    verified = false;
                    break;
                }
                verified = pass == EXTRA_VERIFY_PASSES || t.elapsed() <= opts.delay;
            }
            if verified {
                if problematic {
                    stats.recovered += 1;
                    runs.push(cur_u32, Flag::R);
                    paint(cells, cell_idx, Cell::Rec, on_cell);
                }
                // Sanos regenerados: solo contador, sin registro (semántica
                // de siempre).
            } else {
                stats.bad += 1;
                runs.push(cur_u32, Flag::B);
                *last_bad = cur_u32 as i64;
                paint(cells, cell_idx, Cell::Bad, on_cell);
            }
        }
        // La unidad es ahora el bloque: la descarga Every la cierra tras la
        // verificación (la garantía se aplica a lo verificado).
        if opts.sync == SyncLevel::Every {
            if let Err(e) = sync_now(src, false, stats) {
                *error = Some(format!("fallo de descarga (fsync) tras el bloque bulk: {e}"));
            }
        }
    } else {
        // Degradación: sector a sector sobre los mismos datos, con los
        // reintentos y descargas de la ruta clásica. Sin comparación previa:
        // una escritura parcial puede hacer el destino "parecido" y aun así
        // hay que verificar cada sector (el vuelco ya falló una vez).
        let mut dopts = (*opts).clone();
        dopts.compare = false;
        for i in 0..n {
            let mut sbuf = [0u8; SECTOR_SIZE];
            sbuf.copy_from_slice(&data[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE]);
            let cur_u32 = (l0 + i as u64) as u32;
            write_verify(
                src,
                &dopts,
                &mut sbuf,
                cur_u32,
                cell_idx_for(cur_u32, grid_start, cell_span),
                cells,
                runs,
                last_bad,
                stats,
                on_cell,
                prob.get(i).copied().unwrap_or(false),
                error,
            );
        }
    }
    bulk.clear();
}

/// Poll del monitor + reporte de progreso cada `POLL_SECTORS` sectores.
/// Avanza `last_done` hasta la frontera `commit` (inclusiva; `None` la
/// congela — con el escritor bulk, lo pendiente jamás se declara hecho).
/// El hook `ui` (panel vivo) se sondea por TIEMPO (cada `UI_TICK`),
/// no por sectores: su `false` aborta el pase (ESC).
fn poll_and_progress<S: SectorSource + ?Sized>(
    src: &mut S,
    opts: &EngineOptions,
    hooks: &mut RunHooks<'_>,
    since_poll: &mut u64,
    last_done: &mut u32,
    cur_u32: u32,
    commit: Option<u32>,
    stats: &mut EngineStats,
    aborted: &mut bool,
    error: &mut Option<String>,
    cells: &[Cell; GRID_CELLS],
    last_ui: &mut Instant,
    last_flush: &mut Instant,
) {
    if error.is_some() {
        // RF-5: una caída de escritura de infraestructura ya
        // registrada detiene la pasada sin avanzar el progreso comitable.
        *aborted = true;
        return;
    }
    if let Some(b) = commit {
        *last_done = b;
    }
    *since_poll += 1;
    // Cadencia NORMAL por sectores; pero en medio lento un poll entero (8192
    // sectores) puede tardar horas en un clúster malo. El progreso SE GUARDA
    // cada PROGRESS_FLUSH_SECS pase lo que pase (cortes de luz, reinicios):
    // el checkpoint nunca envejece más de un minuto.
    if *since_poll < POLL_SECTORS && last_flush.elapsed() < Duration::from_secs(PROGRESS_FLUSH_SECS)
    {
        if hooks.ui.is_some() && last_ui.elapsed() >= UI_TICK {
            *last_ui = Instant::now();
            if !hooks.ui.as_mut().unwrap()(cells, stats, cur_u32) {
                *aborted = true;
            }
        }
        return;
    }
    *since_poll = 0;
    *last_flush = Instant::now();
    if let Some(m) = hooks.monitor.as_mut() {
        if matches!(
            m.poll(&PollInfo {
                sector: cur_u32,
                stats: *stats,
                elapsed_ms: 0,
            }),
            MonitorAction::Abort
        ) {
            *aborted = true;
            return;
        }
    }
    if let Some(f) = hooks.ui.as_mut() {
        *last_ui = Instant::now();
        if !f(cells, stats, cur_u32) {
            *aborted = true;
            return;
        }
    }
    if let Some(f) = hooks.progress.as_mut() {
        // RF-10: el mapa/estado nunca puede declarar más de lo
        // descargado — SIEMPRE se descarga el destino antes de comitar.
        // Con el escritor bulk delante, `commit` es la frontera volcada y
        // verificada; `None` = no hay prefijo comitable todavía.
        if let Some(b) = commit {
            if opts.sync == SyncLevel::Checkpoint {
                if let Err(e) = sync_now(src, false, stats) {
                    *error = Some(format!("fallo de descarga (fsync) antes del checkpoint: {e}"));
                    *aborted = true;
                    return;
                }
            }
            f(b, stats);
        }
    }
}

/// Acumula escrituras de sectores contiguos para volcarlas en bloque. Puro:
/// no escribe, no sincroniza, no decide. `push` devuelve false cuando el
/// sector no cabe (corrida cortada o bloque lleno): el motor vuelca entonces
/// lo pendiente (`start`/`len`/`bytes` con `write_chunk`) y llama a `clear`
/// para reintentar el push. El búfer queda alineado a 4096 — lo que piden
/// los nodos crudos con O_DIRECT (el slab lleva holgura y `head` marca la
/// ventana alineada).
#[derive(Debug)]
pub struct BulkWriter {
    slab: Vec<u8>,
    head: usize,
    n: usize,
    lba0: Option<u64>,
}

impl BulkWriter {
    pub fn new() -> Self {
        let slab = vec![0u8; BULK_WRITE_SECTORS * SECTOR_SIZE + BULK_WRITE_ALIGN];
        let misaligned = slab.as_ptr() as usize % BULK_WRITE_ALIGN;
        let head = (BULK_WRITE_ALIGN - misaligned) % BULK_WRITE_ALIGN;
        Self {
            slab,
            head,
            n: 0,
            lba0: None,
        }
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Primer lba de la corrida pendiente.
    pub fn start(&self) -> Option<u64> {
        self.lba0
    }

    /// Vista de los bytes pendientes, alineada a 4096.
    pub fn bytes(&self) -> &[u8] {
        &self.slab[self.head..self.head + self.n * SECTOR_SIZE]
    }

    /// Encola un sector. `false` = hay que volcar lo pendiente antes de este
    /// sector (corrida cortada por salto de lba o bloque lleno).
    pub fn push(&mut self, lba: u64, bytes: &[u8; SECTOR_SIZE]) -> bool {
        let fits = match self.lba0 {
            None => true,
            Some(l0) => l0 + self.n as u64 == lba,
        } && self.n < BULK_WRITE_SECTORS;
        if !fits {
            return false;
        }
        let off = self.head + self.n * SECTOR_SIZE;
        self.slab[off..off + SECTOR_SIZE].copy_from_slice(bytes);
        self.n += 1;
        if self.lba0.is_none() {
            self.lba0 = Some(lba);
        }
        true
    }

    /// Vacía la corrida tras el volcado.
    pub fn clear(&mut self) {
        self.n = 0;
        self.lba0 = None;
    }
}

impl Default for BulkWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Frontera comitable del checkpoint con el escritor bulk delante: el último
/// sector ya volcado y verificado. Una corrida pendiente [l0..l0+n) congela la
/// frontera en l0−1 (el `--resume` arranca en l0). Si la corrida alcanza el
/// sector 0 aún no hay prefijo comitable: `None` — ningún checkpoint puede
/// declarar lo que no está volcado (`last_done` es inclusivo).
pub fn bulk_commit_boundary(bulk: &BulkWriter, cur: u32) -> Option<u32> {
    match bulk.start() {
        Some(0) => None,
        Some(l0) => Some((l0 - 1) as u32),
        None => Some(cur),
    }
}

/// Acumulador de corridas (gramática run-length).
#[derive(Debug, Default)]
pub struct RunBuilder {
    flag: Option<Flag>,
    start: u32,
    len: u32,
    out: Vec<Record>,
}

impl RunBuilder {
    pub fn push(&mut self, sector: u32, flag: Flag) {
        if self.flag == Some(flag) && self.start + self.len == sector {
            self.len += 1;
            return;
        }
        self.flush();
        self.flag = Some(flag);
        self.start = sector;
        self.len = 1;
    }

    fn flush(&mut self) {
        if let Some(flag) = self.flag.take() {
            self.out.push(Record {
                sector: self.start,
                flag,
                run: self.len,
            });
        }
        self.len = 0;
    }

    /// Cierra el tramo en curso y devuelve TODO lo acumulado (la pasada terminó).
    pub fn finish(&mut self) -> Vec<Record> {
        self.flush();
        std::mem::take(&mut self.out)
    }

    /// Records ya CERRADOS acumulados (el tramo en curso no cuenta: aún puede
    /// crecer y partirlo diría menos de lo medido).
    pub fn closed_len(&self) -> usize {
        self.out.len()
    }

    /// Vista de los records cerrados desde `desde` (para el journal).
    pub fn closed_from(&self, desde: usize) -> &[Record] {
        &self.out[desde.min(self.out.len())..]
    }
}

/// Vuelco del journal por cadencia: solo cuando ya hay `JOURNAL_RECORDS` records
/// CERRADOS acumulados. El tramo en curso nunca viaja: aún puede crecer y
/// partirlo dejaría dos registros que dicen menos de lo medido.
fn journal_tick(journal: &mut Option<JournalHook<'_>>, runs: &RunBuilder, journaled: &mut usize) {
    let Some(f) = journal.as_mut() else {
        return;
    };
    let n = runs.closed_len();
    if n - *journaled < JOURNAL_RECORDS {
        return;
    }
    f(runs.closed_from(*journaled));
    *journaled = n;
}

/// Vuelco final del journal: todo lo cerrado que aún no viajó, incluido el último
/// tramo que el `RunBuilder` cierra al terminar la pasada. `cerrados` es la lista
/// completa y en el mismo orden de lo ya enviado, así que el índice la corta justo
/// donde la cadencia se detuvo.
fn journal_flush_all(
    journal: &mut Option<JournalHook<'_>>,
    cerrados: &[Record],
    journaled: &mut usize,
) {
    let Some(f) = journal.as_mut() else {
        return;
    };
    if cerrados.len() <= *journaled {
        return;
    }
    f(&cerrados[*journaled..]);
    *journaled = cerrados.len();
}

fn paint(
    cells: &mut [Cell; GRID_CELLS],
    idx: usize,
    glyph: Cell,
    on_cell: &mut impl FnMut(&[Cell; GRID_CELLS]),
) {
    cells[idx] = glyph;
    on_cell(cells);
}

fn paint_scan(
    cells: &mut [Cell; GRID_CELLS],
    idx: usize,
    on_cell: &mut impl FnMut(&[Cell; GRID_CELLS]),
) {
    if cells[idx] == Cell::Empty {
        cells[idx] = Cell::Scan; // '█' solo si la celda aún está '░'
        on_cell(cells);
    }
}

// ------------------------------------------------ scan paralelo (RF-5/D3) ----

/// Severidad de una celda para fusionar los paneles de varias hebras: lo peor
/// manda. Una celda donde una hebra halló un sector malo no puede quedar
/// pintada como "escaneada" porque otra pasó antes por ella sin hallar nada.
fn cell_severity(c: Cell) -> u8 {
    match c {
        Cell::Empty => 0,
        Cell::Scan => 1,
        Cell::Rec => 2,
        Cell::Band1 => 3,
        Cell::Band2 => 4,
        Cell::Band3 => 5,
        Cell::Delay => 6,
        Cell::Marginal => 7,
        Cell::WriteFail => 8,
        Cell::Bad => 9,
    }
}

fn merge_cells(dst: &mut [Cell; GRID_CELLS], src: &[Cell; GRID_CELLS]) {
    for k in 0..GRID_CELLS {
        if cell_severity(src[k]) > cell_severity(dst[k]) {
            dst[k] = src[k];
        }
    }
}

/// Monitor que solo consulta la bandera compartida de aborto: las hebras no
/// sondean el monitor de salud real (ese lo gobierna el hilo principal, que
/// es dueño de su estado); así el ESC y el Ctrl+C del panel siguen cortando
/// también la fase prescan de cada hebra.
struct AbortFlagMonitor<'a>(&'a std::sync::atomic::AtomicBool);

impl HealthMonitor for AbortFlagMonitor<'_> {
    fn poll(&mut self, _info: &PollInfo) -> MonitorAction {
        if self.0.load(std::sync::atomic::Ordering::Relaxed) {
            MonitorAction::Abort
        } else {
            MonitorAction::Continue
        }
    }
}

/// Mensajes de una hebra al hilo principal (canal std, NF-1: cero crates).
enum WorkerMsg {
    /// Refresco de avance desde el hook `progress` de la hebra: progreso
    /// inclusivo, contadores acumulados y su barra (ya anclada a la
    /// cuadrícula global).
    Progress {
        id: usize,
        last_done: u32,
        stats: EngineStats,
        cells: [Cell; GRID_CELLS],
    },
    /// La hebra terminó (completa o abortada): reporte completo y su barra
    /// final, para que el panel cierre fusionando lo que TODAS vieron.
    Done {
        id: usize,
        rep: EngineReport,
        cells: [Cell; GRID_CELLS],
    },
    /// La hebra no pudo abrir su fuente: su tramo queda sin escanear (el
    /// reporte final declara el error y el resume rehace desde ahí).
    OpenErr { id: usize, msg: String },
    /// La hebra murió sin llegar a reportar (un panic). Su tramo queda sin
    /// declarar: el prefijo común no lo cruza y el resume lo rehace.
    Died { id: usize, msg: String },
    /// Records cerrados de una hebra que aún no están en ningún `.LOG`: el
    /// hilo principal los vuelca al journal. Un solo escritor, cero
    /// interferencias entre hebras sobre el mismo archivo.
    Records { records: Vec<Record> },
}

/// Red de seguridad de cada hebra: si muere por un panic, su aviso llega igual
/// al hilo principal. Sin esto el principal esperaría un `Done` que nunca
/// llega y el escaneo se colgaría en vez de caerse con el panic.
struct ReportGuard {
    tx: std::sync::mpsc::Sender<WorkerMsg>,
    id: usize,
    reported: bool,
}

impl Drop for ReportGuard {
    fn drop(&mut self) {
        if !self.reported {
            let _ = self.tx.send(WorkerMsg::Died {
                id: self.id,
                msg: "la hebra terminó sin reporte (fallo interno)".to_string(),
            });
            self.reported = true;
        }
    }
}

/// `scan` en paralelo sobre sólidos (RF-5; decisión D3; NF-3: el CLI solo lo
/// invoca con medio sólido detectado). Parte `[start, end)` en tramos
/// contiguos alineados al bloque bulk y cada hebra corre su propio `run` —
/// el mismo motor secuencial, con su prescan, su prefetch y su aislamiento
/// sector a sector — sobre una fuente independiente que la fábrica abre.
/// Lo que cambia es quién manda sobre la consola y el estado, y es SIEMPRE
/// el hilo principal:
/// - fusiona la barra celda a celda por severidad máxima;
/// - sondea `hooks.ui` (ESC/Ctrl+C) cada `UI_TICK` y `hooks.monitor` cada
///   `POLL_SECTORS` sectores de avance, como la pasada secuencial;
/// - comita el checkpoint solo en el prefijo común `min(last_done)`: una
///   hebra veloz jamás declara como escaneado lo que una lenta aún no pasó;
/// - fusiona los records: las hebras reportan los suyos (se filtran sus S/L
///   de borde) y el par S/L global lo fija este hilo; `L` solo si TODAS
///   completaron sin aborto;
/// - une todas las hebras antes de devolver (cero hilos zombis).
pub fn scan_parallel(
    factory: impl Fn() -> std::io::Result<Box<dyn SectorSource>> + Send + Sync + 'static,
    opts: &EngineOptions,
    mut hooks: RunHooks<'_>,
    mut on_cell: impl FnMut(&[Cell; GRID_CELLS]),
) -> EngineReport {
    assert_eq!(opts.mode, RunMode::Scan, "scan_parallel solo sirve a scan");
    assert!(opts.ranges.is_none(), "el escaneo paralelo no usa tramos del mapa (es el bisturí: mono-hilo a propósito)");
    let span = (opts.end - opts.start) as u64;
    let chunk_cfg = opts.bulk.unwrap_or(BULK_CHUNK_DEFAULT) as u64;
    let jobs = opts.jobs.clamp(1, MAX_JOBS);
    // Tramos contiguos alineados al bloque bulk: cada hebra empieza su barrido
    // justo donde lo habría empezado una pasada secuencial.
    let chunk = (span.div_ceil(jobs as u64).div_ceil(chunk_cfg) * chunk_cfg)
        .max(chunk_cfg)
        .min(span);
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut s = opts.start;
    while (s as u64) < opts.end as u64 {
        let e = ((s as u64 + chunk).min(opts.end as u64)) as u32;
        ranges.push((s, e));
        s = e;
    }
    let n = ranges.len();
    if n == 1 {
        let mut src = match factory() {
            Ok(v) => v,
            Err(e) => {
                return EngineReport {
                    records: vec![Record { sector: opts.start, flag: Flag::S, run: 1 }],
                    stats: EngineStats::default(),
                    aborted: true,
                    last_sector: opts.start,
                    error: Some(format!("no se pudo abrir la fuente: {e}")),
                };
            }
        };
        return run(&mut *src, opts, hooks, &mut on_cell);
    }

    let cell_span = span.div_ceil(GRID_CELLS as u64);
    let factory = std::sync::Arc::new(factory);
    let (tx, rx) = std::sync::mpsc::channel::<WorkerMsg>();
    let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut w_stats = vec![EngineStats::default(); n];
    let mut w_cells = vec![[Cell::Empty; GRID_CELLS]; n];
    let mut w_last: Vec<Option<u32>> = vec![None; n];
    let mut finals: Vec<Option<EngineReport>> = vec![None; n];
    let mut open_errs: Vec<Option<String>> = vec![None; n];
    let mut died: Vec<Option<String>> = vec![None; n];
    // El journal de la pasada paralela lo escribe SOLO este hilo.
    let mut main_journal: Option<JournalHook<'_>> = hooks.journal.take();

    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (id, &(ws, we)) in ranges.iter().enumerate() {
            let mut sopts = opts.clone();
            sopts.start = ws;
            sopts.end = we;
            sopts.grid_anchor = Some((opts.start, cell_span));
            sopts.jobs = 1;
            let tx = tx.clone();
            let abort = abort.clone();
            let factory = factory.clone();
            handles.push(scope.spawn(move || {
                let mut guard = ReportGuard {
                    tx: tx.clone(),
                    id,
                    reported: false,
                };
                let mut src = match factory() {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.send(WorkerMsg::OpenErr { id, msg: format!("{e}") });
                        guard.reported = true;
                        return;
                    }
                };
                let live_cells = std::cell::RefCell::new([Cell::Empty; GRID_CELLS]);
                let mut progress = |last_done: u32, stats: &EngineStats| {
                    let snap = *live_cells.borrow();
                    let _ = tx.send(WorkerMsg::Progress { id, last_done, stats: *stats, cells: snap });
                };
                // Los records de una hebra viajan al hilo principal por el
                // mismo canal: él es el único que escribe el journal.
                let tx_journal = tx.clone();
                let mut journal = move |recs: &[Record]| {
                    let _ = tx_journal.send(WorkerMsg::Records {
                        records: recs.to_vec(),
                    });
                };
                let mut flag_monitor = AbortFlagMonitor(&abort);
                let mut ui = |_cells: &[Cell; GRID_CELLS], _stats: &EngineStats, _sector: u32| -> bool {
                    !abort.load(std::sync::atomic::Ordering::Relaxed)
                };
                let whooks = RunHooks {
                    backup: None,
                    monitor: Some(&mut flag_monitor as &mut dyn HealthMonitor),
                    progress: Some(&mut progress as &mut dyn FnMut(u32, &EngineStats)),
                    ui: Some(&mut ui as &mut dyn FnMut(&[Cell; GRID_CELLS], &EngineStats, u32) -> bool),
                    journal: Some(&mut journal as &mut dyn FnMut(&[Record])),
                };
                let rep = run(&mut *src, &sopts, whooks, |cells: &[Cell; GRID_CELLS]| {
                    *live_cells.borrow_mut() = *cells;
                });
                let final_cells = *live_cells.borrow();
                let _ = tx.send(WorkerMsg::Done {
                    id,
                    rep,
                    cells: final_cells,
                });
                guard.reported = true;
            }));
        }
        drop(tx);

        let mut done_count = 0usize;

        let t0 = Instant::now();
        let mut last_ui = t0;
        let mut last_flush = t0;
        let mut last_commit: Option<u32> = None;
        let mut last_monitor_head = opts.start;
        let mut painted = [Cell::Empty; GRID_CELLS];

        while done_count < n {
            if let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMsg::Progress { id, last_done, stats, cells } => {
                        w_last[id] = Some(last_done.max(w_last[id].unwrap_or(ranges[id].0)));
                        w_stats[id] = stats;
                        w_cells[id] = cells;
                    }
                    WorkerMsg::Done { id, rep, cells } => {
                        w_last[id] = Some(rep.last_sector.max(w_last[id].unwrap_or(ranges[id].0)));
                        w_stats[id] = rep.stats;
                        w_cells[id] = cells;
                        finals[id] = Some(rep);
                        done_count += 1;
                    }
                    WorkerMsg::OpenErr { id, msg } => {
                        open_errs[id] = Some(msg);
                        done_count += 1;
                    }
                    WorkerMsg::Died { id, msg } => {
                        died[id] = Some(msg);
                        done_count += 1;
                    }
                    WorkerMsg::Records { records } => {
                        if let Some(f) = main_journal.as_mut() {
                            f(&records);
                        }
                    }
                }
                continue; // drenar sin dormir: los refrescos llegan en ráfagas
            }

            // Barra fusionada, contadores fusionados, prefijo comitable y
            // cabeza de avance.
            let mut merged_cells = [Cell::Empty; GRID_CELLS];
            let mut merged = EngineStats::default();
            let mut prefix: Option<u32> = Some(opts.end - 1);
            let mut head = opts.start;
            for i in 0..n {
                merge_cells(&mut merged_cells, &w_cells[i]);
                merged = merged.merge(&w_stats[i]);
                let c = match w_last[i] {
                    Some(x) => Some(x.min(ranges[i].1 - 1)),
                    // Sin reporte aún: el prefijo no puede cruzar el inicio del tramo.
                    None => ranges[i].0.checked_sub(1),
                };
                prefix = match (prefix, c) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    _ => None,
                };
                head = head.max(w_last[i].unwrap_or(opts.start));
            }

            let now = Instant::now();
            // Checkpoint solo en el prefijo común, con la cadencia de la pasada
            // secuencial (por sectores avanzados o por tiempo, lo que llegue antes).
            if let Some(p) = prefix {
                let advanced = match last_commit {
                    None => true,
                    Some(c) => (p as u64) >= (c as u64 + POLL_SECTORS),
                };
                let timed = now - last_flush >= Duration::from_secs(PROGRESS_FLUSH_SECS);
                if last_commit != Some(p) && (advanced || timed) {
                    if let Some(f) = hooks.progress.as_mut() {
                        f(p, &merged);
                    }
                    last_commit = Some(p);
                    last_flush = now;
                }
            }
            // Panel vivo por tiempo (misma cadencia que `run`); su `false`
            // (ESC en el panel) o el Ctrl+C global piden el aborto.
            if now - last_ui >= UI_TICK {
                last_ui = now;
                if merged_cells != painted {
                    on_cell(&merged_cells);
                    painted = merged_cells;
                }
                let cont = match hooks.ui.as_mut() {
                    Some(f) => f(&merged_cells, &merged, head),
                    None => !crate::tui::interrupted(),
                };
                if !cont || crate::tui::interrupted() {
                    abort.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // Monitor de salud: lo gobierna este hilo, con la cadencia de
            // sectores de la pasada secuencial (sobre el avance de la cabeza).
            if (head as u64 - last_monitor_head as u64) >= POLL_SECTORS {
                last_monitor_head = head;
                if let Some(m) = hooks.monitor.as_mut() {
                    if matches!(
                        m.poll(&PollInfo { sector: head, stats: merged, elapsed_ms: t0.elapsed().as_millis() as u64 }),
                        MonitorAction::Abort
                    ) {
                        abort.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            std::thread::sleep(std::cmp::min(UI_TICK, Duration::from_millis(10)));
        }
        for h in handles {
            let _ = h.join();
        }
        // Cierre del panel: la barra final es la fusión de las barras finales
        // de todas las hebras (lo peor manda en cada celda).
        let mut final_cells = [Cell::Empty; GRID_CELLS];
        for grid in &w_cells {
            merge_cells(&mut final_cells, grid);
        }
        if final_cells != painted {
            on_cell(&final_cells);
        }
    });

    // Informe global: fusión de reportes. Los S/L de cada hebra se descartan;
    // el par global lo fija este hilo, y `L` solo si todo completó limpio.
    let mut stats = EngineStats::default();
    let mut records: Vec<Record> = Vec::new();
    let mut error: Option<String> = None;
    let mut aborted = abort.load(std::sync::atomic::Ordering::Relaxed);
    for (i, slot) in finals.into_iter().enumerate() {
        if let Some(rep) = slot {
            stats = stats.merge(&rep.stats);
            aborted |= rep.aborted;
            if error.is_none() {
                error = rep.error;
            }
            records.extend(rep.records.into_iter().filter(|r| r.flag != Flag::S && r.flag != Flag::L));
        }
        if let Some(m) = open_errs[i].take() {
            aborted = true;
            if error.is_none() {
                error = Some(format!("la hebra {}/{n} no pudo abrir su fuente: {m}", i + 1));
            }
        }
        if let Some(m) = died[i].take() {
            aborted = true;
            if error.is_none() {
                error = Some(format!("la hebra {}/{n} no terminó: {m}", i + 1));
            }
        }
    }
    // Prefijo final exacto (con todos los Done, `last_done` es el real).
    let mut prefix: Option<u32> = Some(opts.end - 1);
    for i in 0..n {
        let c = match w_last[i] {
            Some(x) => Some(x.min(ranges[i].1 - 1)),
            None => ranges[i].0.checked_sub(1),
        };
        prefix = match (prefix, c) {
            (Some(a), Some(b)) => Some(a.min(b)),
            _ => None,
        };
    }
    let completed = !aborted && error.is_none();
    let last_sector = if completed { opts.end - 1 } else { prefix.unwrap_or(opts.start) };

    let mut records = crate::log::DiskLog::merge_runs(records);
    records.insert(0, Record { sector: opts.start, flag: Flag::S, run: 1 });
    if completed {
        records.push(Record { sector: opts.end - 1, flag: Flag::L, run: 1 });
    }
    // Mismo orden canónico que `run`: por sector y bandera (el log y el panel
    // ven exactamente la misma secuencia que en la pasada mono-hilo).
    records.sort_by_key(|r| (r.sector, r.flag.char()));

    // Commit final espejo de `run`: con caída de infraestructura no se comita;
    // con hebras abortadas solo comita el prefijo volcado.
    if error.is_none() {
        let fin = if completed { Some(opts.end - 1) } else { prefix };
        if let (Some(p), Some(f)) = (fin, hooks.progress.as_mut()) {
            f(p, &stats);
        }
    }

    EngineReport { records, stats, aborted, last_sector, error }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io;

    /// Fuente de prueba: sectores "malos" (lectura falla hasta escribir),
    /// sectores "lentos" (sueño fijo o por banda) y contadores de escrituras.
    struct MockSource {
        sectors: u64,
        broken: HashSet<u64>,   // fallan SIEMPRE al leer (irreparables)
        degraded: HashSet<u64>, // fallan al leer hasta ser reescritos
        slow: HashSet<u64>,     // lectura OK pero > umbral (sueño fijo 15 ms)
        slow_ms: std::collections::HashMap<u64, u64>, // lectura OK con sueño exacto (bandas de latencia)
        written: HashSet<u64>,
        writes: Vec<u64>,   // escrituras EFFECTIVAS
        attempts: Vec<u64>, // intentos de escritura (incl. fallidos)
        written_bytes: Vec<(u64, u8)>, // contenido recibido en cada escritura efectiva
        noop: Option<u64>,  // hacer write falla en este sector (fallo de medio)
        // Modelado de contenido para la battery `TestWrite`:
        content: std::collections::HashMap<u64, [u8; SECTOR_SIZE]>, // lo que hay tras escribir
        lie: std::collections::HashMap<u64, HashSet<u8>>, // el sector miente al releer
                                                           // un contenido cuyo byte es `pattern`
        verify_calls: usize, // llamadas a verify_chunk (--verify)
        // registro de eventos del camino de escritura
        // (r=lectura, w=escritura OK, f=descarga, F=descarga full de cierre).
        events: Vec<&'static str>,
        flushes: usize,
        fail_flush: bool, // fsync falla siempre (fallo de infraestructura inyectado)
        chunk_calls: Vec<(u64, usize)>, // lecturas bulk observadas: (lba, sectores)
        chunk_writes: Vec<(u64, usize)>, // escrituras bulk observadas: (lba0, sectores)
        fail_chunk: Option<u64>, // la escritura bulk falla en el bloque que arranca aquí
        phys: usize, // tamaño de bloque físico simulado (4Kn cuando 4096)
        dead_blocks: HashSet<u64>, // bloques físicos muertos: toda lectura suya falla
        dead_blk_reads: std::collections::HashMap<u64, u64>, // intentos de lectura sobre un bloque muerto
        clone_shape: Option<std::sync::Arc<CloneShape>>, // si se habilita el lector clonado
    }

    /// Configuración compartida entre la fuente y su lector clonado: el lector
    /// vive en otra hebra y debe fallar o demorar exactamente donde la fuente.
    /// `reads` registra lo que el lector anticipado leyó de verdad.
    struct CloneShape {
        sectors: u64,
        broken: HashSet<u64>,
        degraded: HashSet<u64>,
        slow: HashSet<u64>,
        slow_ms: std::collections::HashMap<u64, u64>,
        reads: std::sync::Mutex<Vec<(u64, usize)>>,
    }

    struct MockReader {
        shape: std::sync::Arc<CloneShape>,
    }

    impl ChunkReader for MockReader {
        fn read_at(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
            let count = buf.len() / SECTOR_SIZE;
            self.shape.reads.lock().unwrap().push((lba, count));
            if lba >= self.shape.sectors || lba + count as u64 > self.shape.sectors {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "fuera de rango"));
            }
            for i in 0..count {
                let s = lba + i as u64;
                if self.shape.slow_ms.contains_key(&s) || self.shape.slow.contains(&s) {
                    // El lector anticipado también demora en la zona lenta: así
                    // el veredicto de latencia sale del dispositivo real.
                    std::thread::sleep(Duration::from_millis(15));
                }
                if self.shape.broken.contains(&s) || self.shape.degraded.contains(&s) {
                    return Err(io::Error::other("sector roto (simulación)"));
                }
            }
            Ok(())
        }
    }

    impl MockSource {
        fn new(sectors: u64) -> Self {
            Self {
                sectors,
                broken: HashSet::new(),
                degraded: HashSet::new(),
                slow: HashSet::new(),
                slow_ms: std::collections::HashMap::new(),
                written: HashSet::new(),
                writes: Vec::new(),
                attempts: Vec::new(),
                written_bytes: Vec::new(),
                noop: None,
                content: std::collections::HashMap::new(),
                lie: std::collections::HashMap::new(),
                verify_calls: 0,
                events: Vec::new(),
                flushes: 0,
                fail_flush: false,
                chunk_calls: Vec::new(),
                chunk_writes: Vec::new(),
                fail_chunk: None,
                phys: SECTOR_SIZE,
                dead_blocks: HashSet::new(),
                dead_blk_reads: std::collections::HashMap::new(),
                clone_shape: None,
            }
        }

        /// Habilita el lector clonado (camino del prefetch) replicando la
        /// configuración de fallos y demoras de la fuente.
        fn enable_clone(&mut self) {
            self.clone_shape = Some(std::sync::Arc::new(CloneShape {
                sectors: self.sectors,
                broken: self.broken.clone(),
                degraded: self.degraded.clone(),
                slow: self.slow.clone(),
                slow_ms: self.slow_ms.clone(),
                reads: std::sync::Mutex::new(Vec::new()),
            }));
        }

        /// Lo que el lector anticipado leyó de verdad: (lba, sectores).
        fn clone_reads(&self) -> Vec<(u64, usize)> {
            self.clone_shape
                .as_ref()
                .map(|s| s.reads.lock().unwrap().clone())
                .unwrap_or_default()
        }
    }

    impl SectorSource for MockSource {
        fn sector_count(&self) -> u64 {
            self.sectors
        }

        fn phys_block(&self) -> usize {
            self.phys
        }

        /// Solo los mocks con `enable_clone()` exponen lector anticipado: los
        /// demás prescanian por el bucle secuencial (tests deterministas).
        fn reader_clone(&self) -> Option<Box<dyn ChunkReader>> {
            let sh = self.clone_shape.as_ref()?;
            Some(Box::new(MockReader { shape: sh.clone() }))
        }

        fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
            self.events.push("r");
            if lba >= self.sectors {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "fuera de rango"));
            }
            if self.phys > SECTOR_SIZE {
                // En 4Kn cada lectura lógica provoca la lectura del bloque
                // físico completo: un bloque muerto falla siempre.
                let blk = lba * SECTOR_SIZE as u64 / self.phys as u64;
                if self.dead_blocks.contains(&blk) {
                    *self.dead_blk_reads.entry(blk).or_insert(0) += 1;
                    return Err(io::Error::other("bloque físico muerto (simulación 4Kn)"));
                }
            }
            if let Some(&ms) = self.slow_ms.get(&lba) {
                std::thread::sleep(Duration::from_millis(ms));
            } else if self.slow.contains(&lba) {
                std::thread::sleep(Duration::from_millis(15));
            }
            if self.broken.contains(&lba)
                || (self.degraded.contains(&lba) && !self.written.contains(&lba))
            {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "error de lectura simulado",
                ));
            }
            if let Some(c) = self.content.get(&lba) {
                // El sector conserva lo escrito; miente al releer un contenido
                // cuyo primer byte está en su lista de patrones adversos.
                *buf = *c;
                if self.lie.get(&lba).is_some_and(|pats| pats.contains(&buf[0])) {
                    buf[1] ^= 0xFF;
                }
                return Ok(());
            }
            buf[0] = lba as u8;
            Ok(())
        }

        // Bulk observado: cuenta cada llamada (lba, sectores) y delega sector a
        // sector, como un backend sin paso bulk real; los retardos inyectados
        // vía read_sector afectan el tiempo del bloque, como en un medio lento.
        fn read_chunk(&mut self, lba: u64, count: usize, buf: &mut [u8]) -> io::Result<()> {
            self.chunk_calls.push((lba, count));
            let mut tmp = [0u8; SECTOR_SIZE];
            for i in 0..count {
                self.read_sector(lba + i as u64, &mut tmp)?;
                buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE].copy_from_slice(&tmp);
            }
            Ok(())
        }

        fn write_sector(&mut self, lba: u64, buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
            self.attempts.push(lba);
            if self.phys > SECTOR_SIZE {
                // Físico > lógico (4Kn/512e): escribir un sector es reescribir el
                // bloque físico completo (RMW que preserva vecinos). Bloque
                // muerto ⇒ la ventana está ilegible y la escritura se rechaza.
                let blk = lba * SECTOR_SIZE as u64 / self.phys as u64;
                if self.dead_blocks.contains(&blk) {
                    return Err(io::Error::other("ventana física ilegible (simulación)"));
                }
            }
            if Some(lba) == self.noop {
                return Err(io::Error::new(io::ErrorKind::Other, "write prohibido"));
            }
            self.writes.push(lba);
            self.written.insert(lba);
            self.written_bytes.push((lba, buf[0]));
            self.content.insert(lba, *buf);
            self.events.push("w");
            Ok(())
        }

        // Bulk observado por la escritura: cuenta el bloque, falla a voluntad
        // (bloque completo que incluye el sector `noop`, o `fail_chunk` exacto)
        // y registra cada sector volcado como escritura efectiva SIN pasar por
        // `write_sector`: así los tests distinguen la unidad bulk del bisturí.
        fn write_chunk(&mut self, lba: u64, count: usize, buf: &[u8]) -> io::Result<()> {
            self.chunk_writes.push((lba, count));
            if self.fail_chunk == Some(lba) {
                return Err(io::Error::other("fallo bulk inyectado"));
            }
            if self.phys > SECTOR_SIZE {
                // Como el backend real: el chunk toca bloques físicos completos;
                // si alguno está muerto, el vuelco entero se rechaza.
                let phys = self.phys as u64;
                let byte_lo = lba * SECTOR_SIZE as u64;
                let blk_lo = byte_lo / phys;
                let blk_hi = (byte_lo + count as u64 * SECTOR_SIZE as u64 - 1) / phys;
                if (blk_lo..=blk_hi).any(|b| self.dead_blocks.contains(&b)) {
                    return Err(io::Error::other("chunk toca una ventana física muerta (simulación)"));
                }
            }
            if self.noop.is_some_and(|s| (lba..lba + count as u64).contains(&s)) {
                return Err(io::Error::new(io::ErrorKind::Other, "write prohibido"));
            }
            let mut sec = [0u8; SECTOR_SIZE];
            for i in 0..count {
                sec.copy_from_slice(&buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE]);
                self.writes.push(lba + i as u64);
                self.written.insert(lba + i as u64);
                self.written_bytes.push((lba + i as u64, sec[0]));
                self.content.insert(lba + i as u64, sec);
                self.events.push("W"); // 'W': escritura bulk observada
            }
            Ok(())
        }

        // Con `--verify` el mock cuenta las comprobaciones y delega en la
        // lectura (como cualquier backend sin acceso ATA directo).
        fn verify_chunk(&mut self, lba: u64, count: usize, _timeout: Duration) -> io::Result<()> {
            self.verify_calls += 1;
            let mut tmp = [0u8; SECTOR_SIZE];
            for i in 0..count {
                self.read_sector(lba + i as u64, &mut tmp)?;
            }
            Ok(())
        }

        // la descarga queda observada (eventos + contador) y puede
        // fallar a voluntad para probar los abortos limpios (RF-5).
        fn sync_to_media(&mut self, full: bool) -> io::Result<()> {
            self.flushes += 1;
            self.events.push(if full { "F" } else { "f" });
            if self.fail_flush {
                return Err(io::Error::other("fsync inyectado"));
            }
            Ok(())
        }
    }

    fn fast_opts(mode: RunMode, start: u32, end: u32) -> EngineOptions {
        let mut o = EngineOptions::new(mode, start, end);
        o.delay = Duration::from_millis(5); // umbral inyectable (mock duerme 15 ms)
        o.bands = None; // sin clasificación: umbral único, retardos sin flag
        o
    }

    /// Opciones con bandas de latencia activas (delay = umbral superior T4).
    fn banded_opts(mode: RunMode, start: u32, end: u32, bands: [u64; 4]) -> EngineOptions {
        let mut o = EngineOptions::new(mode, start, end);
        o.set_bands(Some(bands));
        o
    }

    fn collect() -> impl FnMut(&[Cell; GRID_CELLS]) {
        |_| {}
    }

    fn hooks_empty() -> RunHooks<'static> {
        RunHooks {
            backup: None,
            monitor: None,
            progress: None,
            ui: None,
            journal: None,
        }
    }

    #[test]
    fn scan_detecta_malos_y_delays_sin_escribir() {
        let mut src = MockSource::new(100);
        src.broken.insert(40);
        src.broken.insert(41);
        src.slow.insert(60);
        let rep = run(&mut src, &fast_opts(RunMode::Scan, 0, 100), hooks_empty(), collect());
        assert_eq!(src.writes.len(), 0, "Scan no escribe");
        assert_eq!(rep.stats.bad, 2);
        assert_eq!(rep.stats.delays, 1);
        assert!(!rep.aborted);
        assert_eq!(rep.last_sector, 99);
        // S/L + corrida B de longitud 2.
        let flags: Vec<_> = rep
           .records
           .iter()
           .map(|r| (r.sector, r.flag.char(), r.run))
           .collect();
        assert_eq!(flags, vec![(0, 'S', 1), (40, 'B', 2), (99, 'L', 1)]);
    }

    #[test]
    fn default_no_toca_ilegibles_sin_escribir_ceros() {
        let mut src = MockSource::new(100);
        src.degraded.insert(10);
        src.broken.insert(50);
        let rep = run(&mut src, &fast_opts(RunMode::Repair, 0, 100), hooks_empty(), collect());
        // Sin allow_data_loss: ningún ilegible se reescribe con ceros.
        assert_eq!(src.writes.len(), 0);
        assert_eq!(rep.stats.recovered, 0);
        assert_eq!(rep.stats.bad, 2);
        assert_eq!(rep.stats.data_lost, 0);
        let flags: Vec<_> = rep
           .records
           .iter()
           .map(|r| (r.sector, r.flag.char(), r.run))
           .collect();
        assert_eq!(flags, vec![(0, 'S', 1), (10, 'B', 1), (50, 'B', 1), (99, 'L', 1)]);
    }

    #[test]
    fn allow_data_loss_recupera_degraded_y_deja_broken() {
        let mut src = MockSource::new(100);
        src.degraded.insert(10);
        src.broken.insert(50);
        let mut opts = fast_opts(RunMode::Repair, 0, 100);
        opts.allow_data_loss = true;
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        assert_eq!(rep.stats.recovered, 1);
        assert_eq!(rep.stats.bad, 1);
        // Ambos (degraded y broken) fallaron la lectura inicial ⇒ el
        // write-back no pudo preservar los datos originales (ceros).
        assert_eq!(rep.stats.data_lost, 2);
    }

    /// Bisturí por mapa ajeno: la pasada visita SOLO los tramos pendientes,
    /// reescribe los pendientes que hoy leen (con su propio contenido) y respeta
    /// el default seguro sobre los ilegibles.
    #[test]
    fn quirurgica_solo_toca_los_tramos_del_mapa() {
        let mut src = MockSource::new(1000);
        src.broken.insert(50);
        let mut o = fast_opts(RunMode::Repair, 0, 1000);
        o.prescan = true; // con tramos del mapa el prescan se ignora: no se barre lo sano
        o.ranges = Some(vec![(10, 12), (50, 51), (300, 302)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.scanned, 5);
        // Los pendientes legibles se reescriben con SU contenido (nunca ciegas).
        assert_eq!(src.writes, vec![10, 11, 300, 301]);
        assert!(src.written_bytes.iter().all(|&(l, b)| b == l as u8));
        // El ilegible no se toca sin --allow-data-loss.
        assert!(!src.written.contains(&50));
        assert_eq!(rep.stats.recovered, 4);
        assert_eq!(rep.stats.bad, 1);
        assert_eq!(rep.stats.data_lost, 0);
        // Los huecos entre tramos son sectores saltados gracias al mapa.
        assert_eq!(rep.stats.healthy_skipped, 995);
        // Un fallo no fusiona runs a ambos lados de su hueco.
        let runs: Vec<(u32, char, u32)> = rep
            .records
            .iter()
            .map(|r| (r.sector, r.flag.char(), r.run))
            .collect();
        assert_eq!(
            runs,
            vec![
                (0, 'S', 1),
                (10, 'R', 2),
                (50, 'B', 1),
                (300, 'R', 2),
                (999, 'L', 1),
            ]
        );
    }

    /// En `scan` quirúrgico tampoco se escribe nada, pero la visita se ciñe a
    /// los tramos (barato: verificar hoy lo que un mapa dejó pendiente).
    #[test]
    fn quirurgica_scan_visita_solo_los_tramos() {
        let mut src = MockSource::new(1000);
        src.broken.insert(50);
        let mut o = fast_opts(RunMode::Scan, 0, 1000);
        o.prescan = true;
        o.ranges = Some(vec![(10, 12), (50, 51)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.scanned, 3);
        assert_eq!(rep.stats.bad, 1);
        assert!(src.writes.is_empty());
        assert_eq!(rep.stats.healthy_skipped, 997);
    }

    #[test]
    fn repair_no_toca_sectores_sanos() {        let mut src = MockSource::new(50);
        let rep = run(&mut src, &fast_opts(RunMode::Repair, 0, 50), hooks_empty(), collect());
        assert!(src.writes.is_empty());
        assert_eq!(rep.stats.bad, 0);
        assert_eq!(rep.stats.recovered, 0);
    }

    #[test]
    fn regenerate_reescribe_todo_el_rango() {
        let mut src = MockSource::new(40);
        let rep = run(&mut src, &fast_opts(RunMode::Regenerate, 0, 40), hooks_empty(), collect());
        assert_eq!(src.writes.len(), 40);
        assert_eq!(rep.stats.regenerated_ok, 40);
        // Los sanos regenerados no generan registros (como el formato histórico).
        let flags: Vec<char> = rep.records.iter().map(|r| r.flag.char()).collect();
        assert_eq!(flags, vec!['S', 'L']);
    }

    #[test]
    fn write_fallido_marca_bad_y_cerca_lote_1() {
        let mut src = MockSource::new(30);
        src.degraded.insert(5);
        src.noop = Some(5); // medio no permite escribir ese sector
        let mut opts = fast_opts(RunMode::Repair, 0, 30);
        opts.allow_data_loss = true; // ilegible: se intenta el write-back
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        assert_eq!(rep.stats.bad, 1);
        // batch = end-cur = 25 reintentos fallidos sobre el sector 5.
        assert_eq!(src.attempts.iter().filter(|&&s| s == 5).count(), 25);
        assert_eq!(src.writes.iter().filter(|&&s| s == 5).count(), 0);
    }

    /// Respalda en memoria lo que el motor le entrega.
    struct MockBackup {
        puts: Vec<(u64, u8)>, // (lba, primer byte del contenido respaldado)
        fail: bool,
    }

    impl crate::backup::SectorBackup for MockBackup {
        fn put(&mut self, lba: u64, data: &[u8; SECTOR_SIZE]) -> std::io::Result<()> {
            if self.fail {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "backup lleno"));
            }
            self.puts.push((lba, data[0]));
            Ok(())
        }
    }

    fn hooks_with(bk: &mut dyn crate::backup::SectorBackup) -> RunHooks<'_> {
        RunHooks {
            backup: Some(bk),
            monitor: None,
            progress: None,
            ui: None,
            journal: None,
        }
    }

    #[test]
    fn backup_respalda_antes_de_reescribir_sector_lento() {
        let mut src = MockSource::new(20);
        src.slow.insert(7); // legible (contenido = lba) pero lento ⇒ problemático
        let opts = fast_opts(RunMode::Repair, 0, 20);
        let mut bk = MockBackup { puts: Vec::new(), fail: false };
        {
            let rep = run(&mut src, &opts, hooks_with(&mut bk), collect());
            // El write-back del sector lento culmina en la pasada final de
            // verificación (solo comprueba legibilidad) ⇒ recuperado 'R'.
            assert_eq!(rep.stats.recovered, 1);
            assert_eq!(rep.stats.bad, 0);
            assert_eq!(rep.stats.backed_up, 1);
        }
        assert_eq!(src.writes, vec![7]);
        assert_eq!(bk.puts, vec![(7, 7)]); // contenido original, ANTES del write
    }

    #[test]
    fn backup_fallido_impide_la_escritura() {
        let mut src = MockSource::new(20);
        src.slow.insert(7);
        let opts = fast_opts(RunMode::Repair, 0, 20);
        let mut bk = MockBackup { puts: Vec::new(), fail: true };
        {
            let rep = run(&mut src, &opts, hooks_with(&mut bk), collect());
            assert_eq!(rep.stats.recovered, 0);
            assert_eq!(rep.stats.bad, 1);
        }
        assert!(src.writes.is_empty(), "sin respaldo no se escribe");
    }

    #[test]
    fn regenerate_no_respalda_sectores_sanos() {
        let mut src = MockSource::new(10);
        let opts = fast_opts(RunMode::Regenerate, 0, 10);
        let mut bk = MockBackup { puts: Vec::new(), fail: false };
        let rep = run(&mut src, &opts, hooks_with(&mut bk), collect());
        assert_eq!(rep.stats.backed_up, 0); // solo los problemáticos se respaldan
        assert_eq!(src.writes.len(), 10);
    }

    // ------------------------------------------------------------- prescan ----

    /// Barrido por defecto en bloques de 1024; un bloque damnificado degrada a
    /// sub-bloques de 128 y SOLO el sub-bloque problema se aísla sector a
    /// sector. Verificado por conteos de lecturas bulk, sin relojes.
    /// En 4Kn, releer un sector es releer su bloque físico completo: si el
    /// bloque ya murió en esta pasada, sus sectores restantes se registran sin
    /// volver a provocar la misma lectura física (el disco enfermo lo agradece).
    #[test]
    fn prescan_4kn_no_relee_el_bloque_fisico_muerto_sector_a_sector() {
        let mut src = MockSource::new(32);
        src.phys = 4096; // 8 sectores lógicos por bloque físico
        src.dead_blocks.insert(1); // LBA 8..15 mueren con su bloque
        let opts = fast_opts(RunMode::Scan, 0, 32);
        let rep = prescan(&mut src, &opts, &mut hooks_empty(), collect());
        let bad: Vec<u32> = rep
            .problems
            .iter()
            .map(|(s, k)| {
                assert!(matches!(k, ProblemKind::Unreadable));
                *s
            })
            .collect();
        assert_eq!(bad, (8..16).collect::<Vec<u32>>());
        // Dos intentos sobre el bloque muerto: el intento bulk (falla en el
        // sector 8) y la lectura de aislamiento de ese sector 8. Sin el registro
        // por bloque serían 1 (bulk) + 8 (aislamiento) = 9 lecturas condenadas.
        assert_eq!(
            src.dead_blk_reads.get(&1),
            Some(&2),
            "relecturas del bloque muerto: {:?}",
            src.dead_blk_reads
        );
    }

    /// Prescan con hebra anticipada: las mismas lecturas bulk (repartidas entre
    /// la fuente y su lector clonado) y el mismo report. La hebra además NO
    /// anticipa dentro del aislamiento: el bloque que sigue a uno aislado lo lee
    /// la pasada, no la hebra.
    #[test]
    fn prescan_con_prefetch_lee_los_mismos_bloques_y_degrada_igual() {
        let build = || {
            let mut m = MockSource::new(4096);
            for s in 300..330 {
                m.broken.insert(s); // cae dentro del bloque 256..512
            }
            m.enable_clone();
            m
        };
        let mut opts = fast_opts(RunMode::Scan, 0, 4096);
        opts.bulk = Some(256);

        opts.prefetch = false;
        let mut a = build();
        let ra = prescan(&mut a, &opts, &mut hooks_empty(), collect());

        opts.prefetch = true;
        let mut b = build();
        let rb = prescan(&mut b, &opts, &mut hooks_empty(), collect());

        assert_eq!(rb.problems, ra.problems, "mismos problemas");
        assert_eq!(rb.bulk_chunks, ra.bulk_chunks);
        assert_eq!(rb.retried_chunks, ra.retried_chunks);
        assert_eq!(rb.scanned, ra.scanned);

        let mut seq_seq = a.chunk_calls.clone();
        let mut seq_pre = b.chunk_calls.clone();
        seq_pre.extend(b.clone_reads());
        seq_seq.sort();
        seq_pre.sort();
        assert_eq!(seq_pre, seq_seq, "las mismas lecturas bulk, con o sin prefetch");

        // La pasada lee el primer bloque (nada anticipado aún), los sub-bloques
        // del bloque damnificado y el bloque que lo sigue; el resto lo anticipa
        // la hebra lectora.
        assert_eq!(
            b.chunk_calls,
            vec![(0, 256), (256, 128), (384, 128), (512, 256)]
        );
        let pre = b.clone_reads();
        assert!(
            pre.contains(&(256, 256)),
            "la hebra anticipó el bloque damnificado: {pre:?}"
        );
        assert!(!pre.contains(&(512, 256)), "tras un aislamiento no se anticipa");
        assert!(
            pre.contains(&(768, 256)),
            "el prefetch se reanuda al volver al barrido sano"
        );
    }

    /// Aborto por monitor con hebra anticipada: el prescan une su hebra antes de
    /// devolver (cero hilos zombis) y deja de anticipar en el punto de pausa.
    #[test]
    fn prescan_con_prefetch_aborta_sin_dejar_hilos_ni_lecturas_de_mas() {
        let total = (POLL_SECTORS * 2 + 10) as u32;
        let mut src = MockSource::new(total as u64);
        src.enable_clone();
        let mut opts = fast_opts(RunMode::Scan, 0, total);
        opts.bulk = Some(256);
        let mut monitor = AbortAfter { polls_left: 1 };
        let mut hooks = RunHooks {
            backup: None,
            monitor: Some(&mut monitor as &mut dyn HealthMonitor),
            progress: None,
            ui: None,
            journal: None,
        };
        let rep = prescan(&mut src, &opts, &mut hooks, collect());
        assert!(rep.aborted);
        assert_eq!(rep.last_sector, POLL_SECTORS as u32 - 1);
        // Nada anticipado más allá del bloque en curso cuando abortó el monitor.
        let pre = src.clone_reads();
        let ultimo = pre.iter().map(|&(l, _)| l).max().unwrap_or(0);
        assert!(ultimo < POLL_SECTORS + 256, "anticipaciones de más: {pre:?}");
    }

    #[test]
    fn prescan_barra_de_a_1024_y_degrada_en_dos_niveles() {        let opts = fast_opts(RunMode::Scan, 0, 3000);
        let mut src = MockSource::new(3000); // todo sano
        let rep = prescan(&mut src, &opts, &mut hooks_empty(), collect());
        assert_eq!(src.chunk_calls, vec![(0, 1024), (1024, 1024), (2048, 952)]);
        assert_eq!(rep.bulk_chunks, 3);
        assert!(rep.problems.is_empty());

        // Un sector lento damnifica el bloque de 1024: se degrada a sub-bloques
        // de 128; solo el sub-bloque 384-511 (contiene el lento) se aísla.
        let mut src2 = MockSource::new(3000);
        src2.slow.insert(500);
        let rep2 = prescan(&mut src2, &opts, &mut hooks_empty(), collect());
        assert_eq!(rep2.problems, vec![(500, ProblemKind::Slow(4))]);
        assert_eq!(
            src2.chunk_calls,
            vec![
                (0, 1024),
                (0, 128),
                (128, 128),
                (256, 128),
                (384, 128),
                (512, 128),
                (640, 128),
                (768, 128),
                (896, 128),
                (1024, 1024),
                (2048, 952),
            ]
        );
    }

    #[test]
    fn prescan_detecta_y_aisla() {
        let mut src = MockSource::new(300);
        src.broken.insert(150); // en el segundo bloque bulk
        src.slow.insert(260); // en el tercer bloque bulk
        let opts = fast_opts(RunMode::Scan, 0, 300);
        let rep = prescan(&mut src, &opts, &mut hooks_empty(), collect());
        // Con chunk de barrido 1024, 0-299 se lee como un solo bloque: está
        // damnificado ⇒ degrada a sub-bloques de 128: 0-127 queda bulk OK;
        // 128-255 se aísla (contiene el broken); 256-299 se aísla (contiene el
        // slow ⇒ sub-bloque lento). `retried_chunks` cuenta los chunks de nivel
        // superior degradados.
        assert_eq!(rep.bulk_chunks, 1);
        assert_eq!(rep.retried_chunks, 1);
        assert_eq!(
            rep.problems,
            vec![(150, ProblemKind::Unreadable), (260, ProblemKind::Slow(4))]
        );
        assert_eq!(rep.scanned, 300);
        assert!(!rep.aborted);
    }

    #[test]
    fn run_con_prescan_salta_sanos_y_repara_problematicos() {
        let mut src = MockSource::new(300);
        src.degraded.insert(150); // ilegible hasta escribir
        src.slow.insert(250);
        let mut opts = fast_opts(RunMode::Repair, 0, 300);
        opts.allow_data_loss = true; // degraded: write-back explícito
        opts.prescan = true;
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        // Solo los problemáticos reciben ciclo completo.
        assert_eq!(src.writes, vec![150, 250]);
        assert_eq!(rep.stats.recovered, 2);
        assert_eq!(rep.stats.bad, 0);
        assert!(rep.stats.healthy_skipped > 0);
        assert_eq!(rep.stats.scanned, 300);
        let flags: Vec<_> = rep
           .records
           .iter()
           .map(|r| (r.sector, r.flag.char(), r.run))
           .collect();
        assert_eq!(flags, vec![(0, 'S', 1), (150, 'R', 1), (250, 'R', 1), (299, 'L', 1)]);
    }

    #[test]
    fn run_con_prescan_scan_registra_b_y_delays() {
        let mut src = MockSource::new(200);
        src.broken.insert(140);
        src.slow.insert(30);
        // El slow 30 hace lento su bloque (15 ms > 5 ms), así que SÍ se aísla.
        let mut opts = fast_opts(RunMode::Scan, 0, 200);
        opts.prescan = true;
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        assert_eq!(rep.stats.bad, 1);
        assert_eq!(rep.stats.delays, 1);
        assert!(src.writes.is_empty());
    }

    // ------------------------------------------------- bandas y refresh -----

    #[test]
    fn latency_band_clasifica_umbrales() {
        let b = [5u64, 20, 50, 200];
        let d = Duration::from_millis(200);
        assert_eq!(latency_band(Duration::from_millis(4), d, Some(b)), 0);
        assert_eq!(latency_band(Duration::from_millis(6), d, Some(b)), 1);
        assert_eq!(latency_band(Duration::from_millis(25), d, Some(b)), 2);
        assert_eq!(latency_band(Duration::from_millis(60), d, Some(b)), 3);
        assert_eq!(latency_band(Duration::from_millis(250), d, Some(b)), 4);
        // Sin bandas (sin clasificación): solo el umbral `delay`.
        assert_eq!(latency_band(Duration::from_millis(15), Duration::from_millis(5), None), 4);
        assert_eq!(latency_band(Duration::from_millis(3), Duration::from_millis(5), None), 0);
        // Flags canónicos de banda .
        assert_eq!(band_flag(1).char(), 'T');
        assert_eq!(band_flag(2).char(), 'U');
        assert_eq!(band_flag(3).char(), 'V');
        assert_eq!(band_flag(4).char(), 'X');
    }

    // Umbrales y sueño elegidos con margen ancho: en runners compartidos
    // `thread::sleep` puede pasarse decenas de ms, y el test quedaría flaky.
    #[test]
    fn scan_clasifica_bandas_y_escribe_flags() {
        let mut src = MockSource::new(50);
        src.slow_ms.insert(10, 15); // T1 → 'T'
        src.slow_ms.insert(11, 17); // T1 contiguo ⇒ corrida T2
        src.slow_ms.insert(20, 120); // T2 → 'U'
        src.slow_ms.insert(30, 250); // T3 → 'V'
        src.slow_ms.insert(40, 600); // T4 → 'X' (retardo)
        let opts = banded_opts(RunMode::Scan, 0, 50, [5, 100, 200, 400]);
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        assert_eq!(src.writes.len(), 0, "Scan no escribe");
        assert_eq!(
            (rep.stats.slow1, rep.stats.slow2, rep.stats.slow3, rep.stats.delays),
            (2, 1, 1, 1)
        );
        let flags: Vec<_> = rep
           .records
           .iter()
           .map(|r| (r.sector, r.flag.char(), r.run))
           .collect();
        assert_eq!(
            flags,
            vec![(0, 'S', 1), (10, 'T', 2), (20, 'U', 1), (30, 'V', 1), (40, 'X', 1), (49, 'L', 1)]
        );
    }

    #[test]
    fn prescan_clasifica_bandas_de_problemas() {
        let mut src = MockSource::new(300);
        // Todos los lentos en el primer bloque: su tiempo total (≈865 ms)
        // supera el retardo (400 ms) ⇒ el bloque se aísla y se mide sector a
        // sector con bandas (margen ancho, ver nota del test anterior).
        src.slow_ms.insert(3, 250); // T3
        src.slow_ms.insert(4, 600); // T4
        src.slow_ms.insert(5, 15); // T1
        let opts = banded_opts(RunMode::Scan, 0, 300, [5, 100, 200, 400]);
        let rep = prescan(&mut src, &opts, &mut hooks_empty(), collect());
        assert_eq!(
            rep.problems,
            vec![
                (3, ProblemKind::Slow(3)),
                (4, ProblemKind::Slow(4)),
                (5, ProblemKind::Slow(1)),
            ]
        );
        assert_eq!(rep.retried_chunks, 1);
        assert_eq!(rep.bulk_chunks, 2);
    }

    /// Prescan con `--verify`: cada bloque (y el aislamiento posterior) se
    /// comprueba vía verify_chunk; el resultado debe ser idéntico al del
    /// prescan por lectura (la verificación no cambia la clasificación,
    /// solo ahorra el transporte de datos donde el medio la soporta).
    #[test]
    fn prescan_con_verify_clasifica_igual_que_por_lectura() {
        let mut src = MockSource::new(300);
        src.broken.insert(130); // cae en el segundo bloque bulk
        let mut opts = fast_opts(RunMode::Scan, 0, 300);
        opts.verify = true;
        let rep = prescan(&mut src, &opts, &mut hooks_empty(), collect());
        assert_eq!(rep.problems, vec![(130, ProblemKind::Unreadable)]);
        assert!(src.verify_calls > 0, "con --verify todo debe pasar por verify_chunk");

        let mut plain = MockSource::new(300);
        plain.broken.insert(130);
        let opts_plain = fast_opts(RunMode::Scan, 0, 300);
        let rep2 = prescan(&mut plain, &opts_plain, &mut hooks_empty(), collect());
        assert_eq!(rep.problems, rep2.problems);
        assert_eq!(rep.bulk_chunks, rep2.bulk_chunks);
        assert_eq!(rep.retried_chunks, rep2.retried_chunks);
    }

    /// Refresh: reescribe los mismos bytes de los lentos (cualquier
    /// banda) y deja intactos los sanos; el ilegible no se toca sin
    /// `--allow-data-loss` (comportamiento `repair`).
    #[test]
    fn refresh_reescribe_lentos_preservando_contenido() {
        let mut src = MockSource::new(40);
        src.slow_ms.insert(10, 15); // T1: Repair no la toca; Refresh sí
        src.slow_ms.insert(20, 600); // T4
        src.degraded.insert(30); // ilegible hasta escribir
        let opts = banded_opts(RunMode::Refresh, 0, 40, [5, 100, 200, 400]);
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        assert_eq!(src.writes, vec![10, 20], "sin permiso no se escribe sobre ilegibles");
        assert_eq!(rep.stats.recovered, 2);
        assert_eq!(rep.stats.bad, 1);
        assert_eq!(rep.stats.data_lost, 0);
        // Refresh conserva el contenido leído (buf[0] == lba en el mock).
        assert_eq!(src.written_bytes, vec![(10, 10), (20, 20)]);
        let flags: Vec<_> = rep
           .records
           .iter()
           .map(|r| (r.sector, r.flag.char(), r.run))
           .collect();
        assert_eq!(flags, vec![(0, 'S', 1), (10, 'R', 1), (20, 'R', 1), (30, 'B', 1), (39, 'L', 1)]);
    }

    /// Repair clásico no refresca bandas T1..T3: solo pinta, no escribe.
    #[test]
    fn repair_no_refresca_bandas_bajas() {
        let mut src = MockSource::new(40);
        src.slow_ms.insert(10, 15); // T1
        src.slow_ms.insert(20, 600); // T4
        let opts = banded_opts(RunMode::Repair, 0, 40, [5, 100, 200, 400]);
        let rep = run(&mut src, &opts, hooks_empty(), collect());
        assert_eq!(src.writes, vec![20], "solo la banda T4 se reescribe");
        assert_eq!(rep.stats.recovered, 1);
        assert_eq!(rep.stats.bad, 0);
    }

    // ------------------------------------------------- monitor y progreso -----

    /// Monitor que aborta tras N polls.
    struct AbortAfter {
        polls_left: u32,
    }
    impl HealthMonitor for AbortAfter {
        fn poll(&mut self, _info: &PollInfo) -> MonitorAction {
            self.polls_left -= 1;
            if self.polls_left == 0 {
                MonitorAction::Abort
            } else {
                MonitorAction::Continue
            }
        }
    }

    #[test]
    fn monitor_puede_abortar_el_pase() {
        let total = (POLL_SECTORS * 2 + 10) as u32;
        let mut src = MockSource::new(total as u64);
        let mut monitor = AbortAfter { polls_left: 1 };
        let mut last_progress = u32::MAX;
        let mut progress = |sector: u32, _s: &EngineStats| {
            last_progress = sector;
        };
        let hooks = RunHooks {
            backup: None,
            monitor: Some(&mut monitor as &mut dyn HealthMonitor),
            progress: Some(&mut progress),
            ui: None,
            journal: None,
        };
        let opts = fast_opts(RunMode::Scan, 0, total);
        let rep = run(&mut src, &opts, hooks, collect());
        assert!(rep.aborted);
        // El poll cae en el múltiplo de POLL_SECTORS; al abortar, el reporte
        // final de progreso deja un checkpoint en ese sector.
        assert_eq!(rep.last_sector, POLL_SECTORS as u32 - 1);
        assert_eq!(last_progress, POLL_SECTORS as u32 - 1);
        // Abortado: sin marca L (span incompleto).
        assert!(!rep.records.iter().any(|r| r.flag == crate::log::Flag::L));
    }

    #[test]
    fn progreso_reporta_al_terminar() {
        let mut last = 0u32;
        let mut src = MockSource::new(50);
        let mut progress = |sector: u32, _s: &EngineStats| {
            last = sector;
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut progress),
            ui: None,
            journal: None,
        };
        let rep = run(&mut src, &fast_opts(RunMode::Scan, 0, 50), hooks, collect());
        assert!(!rep.aborted);
        assert_eq!(last, 49); // último sector (reporte final)
    }

    /// Pausa por ESC: el hook `ui` devuelve false; el pase se
    /// aborta en ese punto y el reporte final de `progress` deja el
    /// checkpoint exactamente ahí (base de `--resume`).
    #[test]
    fn ui_puede_pausar_el_pase_y_deja_checkpoint() {
        let total = (POLL_SECTORS * 2 + 10) as u32;
        let mut src = MockSource::new(total as u64);
        let mut ui_calls = 0u32;
        let mut last_progress = u32::MAX;
        let mut ui = |_cells: &[Cell; GRID_CELLS], _s: &EngineStats, _sec: u32| -> bool {
            ui_calls += 1;
            false // "ESC"
        };
        let mut progress = |sector: u32, _s: &EngineStats| {
            last_progress = sector;
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut progress),
            ui: Some(&mut ui),
            journal: None,
        };
        let rep = run(&mut src, &fast_opts(RunMode::Scan, 0, total), hooks, collect());
        assert!(rep.aborted);
        // El mock es instantáneo: el primer tick cae en el poll de salud
        // (sector POLL_SECTORS-1); si el reloj del test fuera lento podría
        // caer antes por tiempo — el invariante es el checkpoint en la pausa.
        assert!(ui_calls >= 1);
        assert_eq!(rep.last_sector, last_progress);
        assert!(rep.last_sector < total - 1, "se cortó antes del fin");
        assert!(!rep.records.iter().any(|r| r.flag == crate::log::Flag::L));
    }

    // ---- Battery multi-patrón (`TestWrite`, M16) ----

    #[test]
    fn testwrite_quirurgica_pasa_battery_y_anota_r() {
        let mut src = MockSource::new(10);
        let mut o = fast_opts(RunMode::TestWrite, 0, 10);
        o.ranges = Some(vec![(3, 6)]); // solo los sectores 3..=5 son objetivos
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.tested_ok, 3);
        assert_eq!(rep.stats.recovered, 3, "quirúrgica: aprobado = recuperado");
        assert_eq!(rep.stats.marginal, 0);
        assert_eq!(rep.stats.write_fail, 0);
        // 4 patrones + restauración por sector; lo sano fuera de tramos no se toca.
        assert_eq!(src.writes.len(), 3 * 5);
        assert!(src.written.contains(&3) && !src.written.contains(&6));
        assert!(rep.records.iter().any(|r| r.flag == Flag::R && r.sector == 3 && r.run == 3));
    }

    #[test]
    fn testwrite_sector_sensitive_al_patron_anota_marginal() {
        let mut src = MockSource::new(10);
        // El sector 4 miente al releer el patrón 0xAA: battery incompleta,
        // pero escribe y restaura su contenido original sin problema.
        src.lie.insert(4, HashSet::from([0xAA]));
        let mut o = fast_opts(RunMode::TestWrite, 0, 10);
        o.ranges = Some(vec![(4, 5)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.marginal, 1);
        assert_eq!(rep.stats.tested_ok, 0);
        assert_eq!(rep.stats.bad, 0);
        assert!(rep.records.iter().any(|r| r.flag == Flag::M && r.sector == 4));
    }

    #[test]
    fn testwrite_fallo_de_escritura_anota_w() {
        let mut src = MockSource::new(10);
        src.noop = Some(5); // la ruta de escritura falla en el sector 5
        let mut o = fast_opts(RunMode::TestWrite, 0, 10);
        o.ranges = Some(vec![(4, 6)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.write_fail, 1);
        assert_eq!(rep.stats.tested_ok, 1);
        assert!(rep.records.iter().any(|r| r.flag == Flag::W && r.sector == 5));
    }

    #[test]
    fn testwrite_no_puede_restaurar_es_malo_y_en_rango_completo_pierde_dato() {
        let mut src = MockSource::new(10);
        // Miente al releer SU contenido original (byte 4): patrones OK,
        // restauración verificada fallida.
        src.lie.insert(4, HashSet::from([0x04]));
        let rep = run(&mut src, &fast_opts(RunMode::TestWrite, 4, 5), hooks_empty(), collect());
        assert_eq!(rep.stats.bad, 1);
        assert_eq!(rep.stats.marginal, 0);
        assert_eq!(rep.stats.data_lost, 1, "sin sidecar, el contenido quedó destruido");
        assert!(rep.records.iter().any(|r| r.flag == Flag::B && r.sector == 4));
    }

    #[test]
    fn testwrite_ilegible_respetta_la_puerta_de_datos_y_su_battery_es_b() {
        let mut src = MockSource::new(10);
        src.broken.insert(5); // escribe pero jamás relectura nada
        // Sin permiso explícito: ni se intenta la escritura.
        let mut o = fast_opts(RunMode::TestWrite, 4, 6);
        o.ranges = Some(vec![(5, 6)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.bad, 1);
        assert!(!src.attempts.contains(&5));
        // Con permiso: la battery descubre que no relectura → B (no marginal).
        let mut o2 = fast_opts(RunMode::TestWrite, 4, 6);
        o2.ranges = Some(vec![(5, 6)]);
        o2.allow_data_loss = true;
        let mut src2 = MockSource::new(10);
        src2.broken.insert(5);
        let rep2 = run(&mut src2, &o2, hooks_empty(), collect());
        assert_eq!(rep2.stats.bad, 1);
        assert_eq!(rep2.stats.marginal, 0);
        assert_eq!(rep2.stats.data_lost, 1);
        assert!(rep2.records.iter().any(|r| r.flag == Flag::B && r.sector == 5));
    }

    #[test]
    fn testwrite_pendiente_que_relectura_tras_escribir_se_certifica() {
        let mut src = MockSource::new(10);
        // Degradado: ilegible hasta escribir; después relectura bien → la
        // battery completa lo certifica (el caso "pendiente que se remapa").
        src.degraded.insert(5);
        let mut o = fast_opts(RunMode::TestWrite, 4, 6);
        o.ranges = Some(vec![(5, 6)]);
        o.allow_data_loss = true;
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.tested_ok, 1);
        assert_eq!(rep.stats.recovered, 1);
        assert!(rep.records.iter().any(|r| r.flag == Flag::R && r.sector == 5));
    }

    // ---- modelo SyncLevel y defaults por modo ----

    #[test]
    fn resolve_sync_default_por_modo() {
        // Quirúrgicos sobre medio: cada escritura.
        for m in [RunMode::Repair, RunMode::Refresh, RunMode::Regenerate, RunMode::TestWrite] {
            assert_eq!(resolve_sync(m, None), SyncLevel::Every, "{:?}", m);
        }
        // Scan no escribe datos en el medio: sin descargas.
        assert_eq!(resolve_sync(RunMode::Scan, None), SyncLevel::Off);
    }

    #[test]
    fn resolve_sync_exlicito_manda_sobre_el_default() {
        assert_eq!(resolve_sync(RunMode::Repair, Some(SyncLevel::Off)), SyncLevel::Off);
        assert_eq!(resolve_sync(RunMode::Repair, Some(SyncLevel::Checkpoint)), SyncLevel::Checkpoint);
        assert_eq!(resolve_sync(RunMode::Regenerate, Some(SyncLevel::Sector)), SyncLevel::Sector);
        assert_eq!(resolve_sync(RunMode::Scan, Some(SyncLevel::Checkpoint)), SyncLevel::Checkpoint);
    }

    #[test]
    fn sync_level_parse_y_palabra() {
        assert_eq!(SyncLevel::parse("off"), Some(SyncLevel::Off));
        assert_eq!(SyncLevel::parse("checkpoint"), Some(SyncLevel::Checkpoint));
        assert_eq!(SyncLevel::parse("every"), Some(SyncLevel::Every));
        assert_eq!(SyncLevel::parse("SECTOR"), Some(SyncLevel::Sector)); // tolera mayúsculas
        assert_eq!(SyncLevel::parse("sincronica"), None);
        assert_eq!(SyncLevel::parse(""), None);
        assert_eq!(SyncLevel::Off.word(), "off");
        assert_eq!(SyncLevel::Checkpoint.word(), "checkpoint");
        assert_eq!(SyncLevel::Every.word(), "every");
        assert_eq!(SyncLevel::Sector.word(), "sector");
    }

    #[test]
    fn engine_options_arranca_con_el_sync_del_modo() {
        assert_eq!(EngineOptions::new(RunMode::Repair, 0, 4).sync, SyncLevel::Every);
        assert_eq!(EngineOptions::new(RunMode::Scan, 0, 4).sync, SyncLevel::Off);
        assert_eq!(EngineOptions::new(RunMode::TestWrite, 0, 4).sync, SyncLevel::Every);
    }

    // ---- flushing por nivel + orden fsync→checkpoint ----

    #[test]
    fn every_descarga_tras_cada_unidad_y_cierre_full() {
        let mut src = MockSource::new(10);
        src.slow_ms.insert(4, 15);
        src.slow_ms.insert(6, 15);
        let o = fast_opts(RunMode::Refresh, 0, 10); // default del modo: Every
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(src.writes.len(), 2);
        // dos descargas de unidad + una de cierre con la garantía full
        assert_eq!(src.flushes, 3);
        assert!(src.events.contains(&"F"), "cierre con máxima garantía (RF-1)");
        assert_eq!(rep.stats.sync_writes, 3);
    }

    #[test]
    fn sector_baja_antes_de_releer_every_despues_de_verificar() {
        let mut src = MockSource::new(10);
        src.slow_ms.insert(4, 15);
        let mut o = fast_opts(RunMode::Refresh, 0, 10);
        o.sync = SyncLevel::Sector;
        run(&mut src, &o, hooks_empty(), collect());
        let ev = &src.events;
        let wi = ev.iter().position(|&e| e == "w").unwrap();
        let f_rel = ev[wi..].iter().position(|&e| e == "f").unwrap();
        let r_rel = ev[wi..].iter().position(|&e| e == "r").unwrap();
        assert!(f_rel < r_rel, "Sector: la relectura de verificación ve datos ya descargados");

        let mut src2 = MockSource::new(10);
        src2.slow_ms.insert(4, 15);
        let o2 = fast_opts(RunMode::Refresh, 0, 10); // Every
        run(&mut src2, &o2, hooks_empty(), collect());
        let ev2 = &src2.events;
        let wi2 = ev2.iter().position(|&e| e == "w").unwrap();
        let f_rel2 = ev2[wi2..].iter().position(|&e| e == "f").unwrap();
        let r_rel2 = ev2[wi2..].iter().position(|&e| e == "r").unwrap();
        assert!(r_rel2 < f_rel2, "Every: la descarga cierra la unidad verificada");
    }

    #[test]
    fn battery_descarga_una_vez_por_sector() {
        // En la battery la unidad es el sector entero (4 patrones +
        // restauración): una sola descarga, igual en Every que en Sector.
        let mut src = MockSource::new(10);
        let mut o = fast_opts(RunMode::TestWrite, 5, 6);
        o.ranges = Some(vec![(5, 6)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.tested_ok, 1);
        assert_eq!(src.writes.len(), 5, "4 patrones + restauración");
        assert_eq!(src.flushes, 2, "1 por unidad + cierre full");
        let mut o2 = fast_opts(RunMode::TestWrite, 5, 6);
        o2.sync = SyncLevel::Sector;
        let mut src2 = MockSource::new(10);
        let rep2 = run(&mut src2, &o2, hooks_empty(), collect());
        assert_eq!(rep2.stats.tested_ok, 1);
        assert_eq!(src2.flushes, 2, "Sector == Every en battery: la unidad ya es máxima");
    }

    #[test]
    fn checkpoint_descarga_antes_de_comitar_el_estado() {
        // 9000 sectores > POLL_SECTORS: hay comits durante la pasada. Cada
        // llamada al hook de progreso debe ver al menos una descarga hecha.
        let mut src = MockSource::new(9000);
        src.slow_ms.insert(3, 15);
        let mut o = fast_opts(RunMode::Refresh, 0, 9000);
        o.sync = SyncLevel::Checkpoint;
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u64>::new()));
        let s2 = seen.clone();
        let mut prog = move |_: u32, st: &EngineStats| s2.borrow_mut().push(st.sync_writes);
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut prog),
            ui: None,
            journal: None,
        };
        let rep = run(&mut src, &o, hooks, collect());
        assert!(!rep.aborted);
        let seen = seen.borrow();
        assert!(seen.len() >= 2, "comit por poll + comit final");
        assert!(seen.iter().all(|&n| n >= 1), "RF-10: cada comit va precedido de su descarga");
    }

    // ---- abortos limpios ante fallo de descarga ----

    #[test]
    fn fsync_inyectado_aborta_limpio_sin_comitar() {
        let mut src = MockSource::new(100);
        src.slow_ms.insert(4, 15);
        src.fail_flush = true;
        let o = fast_opts(RunMode::Refresh, 0, 100); // Every
        let mut saves = 0usize;
        let mut prog = |_: u32, _: &EngineStats| {
            saves += 1;
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut prog),
            ui: None,
            journal: None,
        };
        let rep = run(&mut src, &o, hooks, collect());
        assert!(rep.aborted);
        let cause = rep.error.clone().unwrap_or_default();
        assert!(cause.contains("fsync"), "causa explícita: {cause}");
        assert_eq!(saves, 0, "RF-5/RF-10: fallada la descarga no se comita estado");
        assert!(rep.records.iter().all(|r| r.flag != Flag::L), "sin registro de fin");
    }

    #[test]
    fn fsync_inyectado_en_checkpoint_no_comita_y_aborta() {
        let mut src = MockSource::new(9000);
        src.slow_ms.insert(3, 15);
        src.fail_flush = true;
        let mut o = fast_opts(RunMode::Refresh, 0, 9000);
        o.sync = SyncLevel::Checkpoint;
        let mut saves = 0usize;
        let mut prog = |_: u32, _: &EngineStats| {
            saves += 1;
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut prog),
            ui: None,
            journal: None,
        };
        let rep = run(&mut src, &o, hooks, collect());
        assert!(rep.aborted);
        assert!(rep.error.is_some());
        assert_eq!(saves, 0);
    }

    #[test]
    fn integration_regenerate_fichero_descarga_por_unidad_y_cierre() {
        // destino = fichero real (FileImage), única garantía observable sin
        // medium real: las descargas ocurren y el cierre pide la máxima.
        // La unidad de descarga en regenerate es ahora el bloque volcado (los
        // 4 sectores de este fixture caben en uno): cada vuelco cierra con su
        // descarga Every y el pase se cierra con la garantía full.
        let dir = std::env::temp_dir().join("regrow-sync-int");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img-regen.bin");
        std::fs::write(&path, vec![7u8; 4 * SECTOR_SIZE]).unwrap();
        let mut img = crate::source::FileImage::open_rw(&path).unwrap();
        let rep = run(&mut img, &fast_opts(RunMode::Regenerate, 0, 4), hooks_empty(), collect());
        assert_eq!(rep.stats.regenerated_ok, 4);
        assert!(
            rep.stats.sync_writes >= 2,
            "descarga del bloque volcado + cierre full: sync_writes={}",
            rep.stats.sync_writes
        );
        // garantía REAL declarada por el backend (sonda de laboratorio), sin promesas:
        if cfg!(target_os = "macos") {
            assert!(img.durability_note().contains("F_FULLFSYNC"));
        } else {
            assert!(img.durability_note().contains("fsync"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- comparar antes de escribir + contador ya-bueno ----

    #[test]
    fn write_decision_igualdad_minima_y_longitud() {
        let a = [1u8; 8];
        assert_eq!(write_decision(&a, &a), WriteCall::AlreadyGood);
        let mut b = a;
        b[3] = 2;
        assert_eq!(write_decision(&a, &b), WriteCall::Write);
        assert_eq!(write_decision(&a[..4], &a), WriteCall::Write); // longitudes distintas
    }

    #[test]
    fn compare_omite_escrituras_identidas_y_cuenta_ya_buena() {
        // regenerate reescribe el contenido leído: con compare, todo destino
        // idéntico se omite sin fingir escritura ni registro.
        let mut src = MockSource::new(8);
        let mut o = fast_opts(RunMode::Regenerate, 0, 8);
        o.compare = true;
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert!(src.writes.is_empty(), "RF-4: destino idéntico → cero escrituras físicas");
        assert_eq!(rep.stats.already_good, 8);
        assert_eq!(rep.stats.regenerated_ok, 0, "no se finge regeneración");
        assert!(
            rep.records.iter().all(|r| r.flag == Flag::S || r.flag == Flag::L),
            "sin registros fingidos: solo los bordes S/L"
        );
    }

    #[test]
    fn compare_off_escribe_lo_que_compare_on_omite() {
        let mut src = MockSource::new(8);
        let rep_off = run(&mut src, &fast_opts(RunMode::Regenerate, 0, 8), hooks_empty(), collect());
        assert_eq!(src.writes.len(), 8);
        assert_eq!(rep_off.stats.already_good, 0);

        let mut src2 = MockSource::new(8);
        let mut o2 = fast_opts(RunMode::Regenerate, 0, 8);
        o2.compare = true;
        let rep2 = run(&mut src2, &o2, hooks_empty(), collect());
        assert!(src2.writes.is_empty());
        assert_eq!(rep2.stats.already_good, 8);
    }

    #[test]
    fn battery_jamas_se_compara() {
        // Invariante : la battery escribe sus 4 patrones siempre;
        // comparar antes de escribir destruiría su propósito.
        let mut src = MockSource::new(10);
        let mut o = fast_opts(RunMode::TestWrite, 5, 6);
        o.ranges = Some(vec![(5, 6)]);
        o.compare = true;
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.tested_ok, 1);
        assert_eq!(src.writes.len(), 5, "4 patrones + restauración, comparación no los toca");
        assert_eq!(rep.stats.already_good, 0);
    }

    // ---- matriz auto auto de --compare ----

    #[test]
    fn compare_auto_solo_en_solido_y_refresh_regenerate() {
        // auto: ON solo en refresh/regenerate sobre medio sólido confirmado
        assert!(resolve_compare(MediaKind::Ssd, RunMode::Refresh, None));
        assert!(resolve_compare(MediaKind::Ssd, RunMode::Regenerate, None));
        // rotacional o desconocido: OFF (honestidad: auto no supone)
        assert!(!resolve_compare(MediaKind::Hdd, RunMode::Refresh, None));
        assert!(!resolve_compare(MediaKind::Unknown, RunMode::Refresh, None));
        assert!(!resolve_compare(MediaKind::Unknown, RunMode::Regenerate, None));
        // repair: escribir es el objetivo; battery y scan: fuera
        assert!(!resolve_compare(MediaKind::Ssd, RunMode::Repair, None));
        assert!(!resolve_compare(MediaKind::Ssd, RunMode::TestWrite, None));
        assert!(!resolve_compare(MediaKind::Ssd, RunMode::Scan, None));
        // el valor explícito manda sobre el default, en ambos sentidos
        assert!(resolve_compare(MediaKind::Hdd, RunMode::Repair, Some(true)));
        assert!(!resolve_compare(MediaKind::Ssd, RunMode::Refresh, Some(false)));
    }

    /// Regla de prescan: `scan` barre por defecto; `repair`/`refresh` son
    /// opt-in; `--no-prescan` manda; bisturí y escritura masiva jamás barrean.
    #[test]
    fn resolve_prescan_reglas() {
        assert!(resolve_prescan(RunMode::Scan, false, false, false));
        assert!(!resolve_prescan(RunMode::Scan, false, true, false)); // --no-prescan
        assert!(!resolve_prescan(RunMode::Scan, true, true, false)); // manda el off
        assert!(!resolve_prescan(RunMode::Repair, false, false, false)); // opt-in
        assert!(resolve_prescan(RunMode::Repair, true, false, false));
        assert!(!resolve_prescan(RunMode::Refresh, false, false, false));
        assert!(resolve_prescan(RunMode::Refresh, true, false, false));
        assert!(!resolve_prescan(RunMode::Regenerate, true, false, false));
        assert!(!resolve_prescan(RunMode::TestWrite, true, false, false));
        assert!(!resolve_prescan(RunMode::Scan, false, false, true)); // tramos del mapa
    }

    // ---- BulkWriter puro (escritura bulk en `regenerate`) ----

    #[test]
    fn bulk_writer_contiguo_llena_hasta_el_cap_y_fuerza_flush() {
        let mut w = BulkWriter::new();
        for i in 0..BULK_WRITE_SECTORS as u64 {
            let sector = [i as u8; SECTOR_SIZE];
            assert!(w.push(i, &sector), "sector {i} cabía en la corrida");
        }
        assert_eq!(w.len(), BULK_WRITE_SECTORS);
        assert!(!w.is_empty());
        assert_eq!(w.start(), Some(0));
        // El 257º contiguo ya no cabe: hay que volcar primero.
        assert!(!w.push(BULK_WRITE_SECTORS as u64, &[9; SECTOR_SIZE]));
        assert_eq!(w.len(), BULK_WRITE_SECTORS);
        // El contenido queda fiel: el sector primero encolado abre la ventana.
        assert_eq!(&w.bytes()[..SECTOR_SIZE], &[0u8; SECTOR_SIZE][..]);
        w.clear();
        assert!(w.push(BULK_WRITE_SECTORS as u64, &[9; SECTOR_SIZE]));
        assert_eq!(w.start(), Some(BULK_WRITE_SECTORS as u64));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn bulk_writer_salto_de_lba_fuerza_flush_primero() {
        let mut w = BulkWriter::new();
        for i in 10..15u64 {
            assert!(w.push(i, &[i as u8; SECTOR_SIZE]));
        }
        assert!(
            !w.push(17, &[17; SECTOR_SIZE]),
            "lba 17 corta la corrida 10..15: hay que volcar primero"
        );
        assert_eq!(w.start(), Some(10));
        assert_eq!(w.len(), 5);
        assert_eq!(w.bytes().len(), 5 * SECTOR_SIZE);
        assert_eq!(
            &w.bytes()[4 * SECTOR_SIZE..5 * SECTOR_SIZE],
            &[14u8; SECTOR_SIZE]
        );
        w.clear();
        assert!(w.push(17, &[17; SECTOR_SIZE]));
        assert_eq!(w.start(), Some(17));
    }

    #[test]
    fn bulk_writer_buffer_alineado_a_4096() {
        let mut w = BulkWriter::new();
        assert_eq!(
            w.bytes().as_ptr() as usize % BULK_WRITE_ALIGN,
            0,
            "búfer vacío alineado"
        );
        for i in 0..300u64 {
            if !w.push(i, &[i as u8; SECTOR_SIZE]) {
                w.clear();
            }
        }
        assert_eq!(
            w.bytes().as_ptr() as usize % BULK_WRITE_ALIGN,
            0,
            "la ventana de volcado mantiene el alineado a 4096"
        );
        assert_eq!(w.bytes().len() % SECTOR_SIZE, 0);
    }

    #[test]
    fn bulk_write_enabled_regla_regenerate_sin_sync_sector() {
        assert!(bulk_write_enabled(RunMode::Regenerate, SyncLevel::Off));
        assert!(bulk_write_enabled(RunMode::Regenerate, SyncLevel::Checkpoint));
        assert!(bulk_write_enabled(RunMode::Regenerate, SyncLevel::Every));
        // Sector: la unidad natural es el sector físico (presión remapeante).
        assert!(!bulk_write_enabled(RunMode::Regenerate, SyncLevel::Sector));
        // Los modos quirúrgicos y el scan no se bulkifican: su valor está en
        // la medida sector a sector.
        for m in [
            RunMode::Scan,
            RunMode::Repair,
            RunMode::Refresh,
            RunMode::TestWrite,
        ] {
            assert!(!bulk_write_enabled(m, SyncLevel::Every));
        }
    }

    #[test]
    fn bulk_commit_congela_la_frontera_mientras_hay_bloque_sin_volcar() {
        let mut w = BulkWriter::new();
        assert_eq!(bulk_commit_boundary(&w, 7), Some(7)); // nada pendiente: frontera normal
        for i in 10..15u64 {
            w.push(i, &[i as u8; SECTOR_SIZE]);
        }
        // La corrida pendiente 10..15 congela la frontera en 9: el resume
        // reharía 10..15, jamás se los salta.
        assert_eq!(bulk_commit_boundary(&w, 14), Some(9));
        assert_eq!(bulk_commit_boundary(&w, 20), Some(9));
        w.clear();
        assert_eq!(bulk_commit_boundary(&w, 20), Some(20));
        // Corrida pendiente que arranca en el 0: no hay prefijo comitable.
        for i in 0..3u64 {
            w.push(i, &[0u8; SECTOR_SIZE]);
        }
        assert_eq!(bulk_commit_boundary(&w, 2), None);
    }

    // ---- BulkWriter integrado en `regenerate` ----

    #[test]
    fn regenerate_bulk_escribe_en_bloques_y_no_por_sector() {
        let mut src = MockSource::new(600);
        let rep = run(
            &mut src,
            &fast_opts(RunMode::Regenerate, 0, 600),
            hooks_empty(),
            collect(),
        );
        assert_eq!(rep.stats.regenerated_ok, 600);
        // ⌈600/256⌉ vuelcos, fieles a los tramos contiguos.
        assert_eq!(src.chunk_writes, vec![(0, 256), (256, 256), (512, 88)]);
        assert_eq!(src.writes.len(), 600);
        assert!(!src.events.contains(&"w"), "cero escrituras sector a sector en tramo sano");
        assert!(src.chunk_calls.is_empty(), "la verificación sigue sector a sector: cero lecturas bulk");
    }

    #[test]
    fn regenerate_bulk_sync_sector_conserva_el_camino_viejo() {
        let mut src = MockSource::new(300);
        let mut o = fast_opts(RunMode::Regenerate, 0, 300);
        o.sync = SyncLevel::Sector; // la unidad natural es el sector físico: sin bulk
        let rep = run(&mut src, &o, hooks_empty(), collect());
        assert_eq!(rep.stats.regenerated_ok, 300);
        assert!(src.chunk_writes.is_empty(), "--sync sector desactiva la escritura bulk");
        assert!(src.events.contains(&"w"), "sector a sector con descarga por sector");
    }

    #[test]
    fn regenerate_bulk_equivale_al_camino_sector_a_sector() {
        // Mismo medio roto: el reporte (stats y records) debe ser IDÉNTICO en
        // bulk que sector a sector.
        let mut s1 = MockSource::new(200);
        let mut s2 = MockSource::new(200);
        for s in [&mut s1, &mut s2] {
            s.broken.insert(5); // ilegible: puerta B sin permiso
            s.slow_ms.insert(12, 15); // lento: candidato problemático
            s.slow_ms.insert(140, 15);
        }
        let rep_b = run(
            &mut s1,
            &fast_opts(RunMode::Regenerate, 0, 200),
            hooks_empty(),
            collect(),
        );
        let mut o2 = fast_opts(RunMode::Regenerate, 0, 200);
        o2.sync = SyncLevel::Sector; // la ruta vieja, como referencia
        let rep_s = run(&mut s2, &o2, hooks_empty(), collect());
        assert_eq!(rep_b.stats.regenerated_ok, rep_s.stats.regenerated_ok);
        assert_eq!(rep_b.stats.recovered, rep_s.stats.recovered);
        assert_eq!(rep_b.stats.bad, rep_s.stats.bad);
        let flags = |rep: &EngineReport| -> Vec<(u32, char)> {
            rep.records
                .iter()
                .map(|r| (r.sector, r.flag.char()))
                .collect()
        };
        assert_eq!(flags(&rep_b), flags(&rep_s), "la gramática del log no cambia");
        assert_eq!(s1.written, s2.written);
    }

    #[test]
    fn regenerate_bulk_flush_fallido_degrada_sin_deshacer_lo_volcado() {
        let mut src = MockSource::new(600);
        src.fail_chunk = Some(256); // el fallo inyectado: el segundo bloque
        let rep = run(
            &mut src,
            &fast_opts(RunMode::Regenerate, 0, 600),
            hooks_empty(),
            collect(),
        );
        assert!(
            src.chunk_writes.contains(&(256, 256)),
            "el vuelco fallido también queda observado"
        );
        // Lo ya volcado (primer bloque y tercero) queda en pie: aditivo, jamás
        // se deshace.
        assert!(src.writes.contains(&0) && src.writes.contains(&255));
        assert!(src.chunk_writes.contains(&(512, 88)), "el tercer bloque sigue en bulk");
        // El bloque caído se rehace sector a sector: un intento por sector
        // (la unidad de reintodo en regenerate es 1).
        let attempts = src
            .attempts
            .iter()
            .filter(|&&s| (256..512).contains(&s))
            .count();
        assert_eq!(attempts, 256);
        assert_eq!(src.writes.len(), 600, "nada se perdió: el rango entero queda escrito");
        assert_eq!(rep.stats.regenerated_ok, 600);
    }

    #[test]
    fn regenerate_bulk_abort_no_declara_el_bloque_sin_volcar() {
        // El poll de salud aborta el pase en el sector 8191; ese sector vive
        // en un bloque aún no volcado: el checkpoint queda en el último
        // sector realmente escrito (los bloques se vuelcan alineados a 256).
        let total = (POLL_SECTORS * 2 + 10) as u32;
        let mut src = MockSource::new(total as u64);
        let mut monitor = AbortAfter { polls_left: 1 };
        let mut last_progress = u32::MAX;
        let mut progress = |sector: u32, _s: &EngineStats| {
            last_progress = sector;
        };
        let hooks = RunHooks {
            backup: None,
            monitor: Some(&mut monitor as &mut dyn HealthMonitor),
            progress: Some(&mut progress),
            ui: None,
            journal: None,
        };
        let rep = run(&mut src, &fast_opts(RunMode::Regenerate, 0, total), hooks, collect());
        assert!(rep.aborted);
        assert_eq!(rep.last_sector, POLL_SECTORS as u32 - 257);
        assert_eq!(last_progress, POLL_SECTORS as u32 - 257);
        assert_eq!(
            src.writes.len() as u32,
            POLL_SECTORS as u32 - 256,
            "solo lo volcado cuenta como hecho"
        );
        assert!(!rep.records.iter().any(|r| r.flag == crate::log::Flag::L));
    }

    #[test]
    fn regenerate_bulk_respeta_tramos_del_mapa() {
        let mut src = MockSource::new(20);
        let mut o = fast_opts(RunMode::Regenerate, 0, 20);
        o.ranges = Some(vec![(2, 6), (10, 13)]);
        let rep = run(&mut src, &o, hooks_empty(), collect());
        // En tramos del mapa todo es problemático: se contabiliza recuperado.
        assert_eq!(rep.stats.recovered, 7);
        assert_eq!(
            src.chunk_writes,
            vec![(2, 4), (10, 3)],
            "la ruptura entre tramos fuerza su propio vuelco"
        );
    }

    #[test]
    fn regenerate_4kn_rechaza_escrituras_cuya_ventana_fisica_esta_muerta() {
        // Físico 4096 > lógico 512: escribir un sector es reescribir el bloque
        // físico completo (RMW que preserva vecinos). Si la ventana está
        // ilegible la escritura se rechaza — el bulk degrada y los sectores del
        // bloque muerto quedan B honestos, nunca escritos a ciegas.
        let mut src = MockSource::new(32);
        src.phys = 4096; // 8 sectores lógicos por bloque físico
        src.dead_blocks.insert(1); // LBA 8..15 mueren con su bloque
        let mut o = fast_opts(RunMode::Regenerate, 0, 32);
        o.allow_data_loss = true; // los ilegibles se reescriben con permiso explícito
        let rep = run(&mut src, &o, hooks_empty(), collect());
        // Bloque muerto: intentado pero jamás escrito (los vecinos quedan intactos).
        for s in 8..16u64 {
            assert!(src.attempts.contains(&s), "sector {s} se intentó");
            assert!(
                !src.writes.contains(&s),
                "ventana ilegible: {s} no se escribe a ciegas"
            );
        }
        assert_eq!(rep.stats.bad, 8);
        assert_eq!(rep.stats.data_lost, 8);
        assert_eq!(rep.stats.regenerated_ok, 24, "el resto del rango se escribe y verifica");
        assert_eq!(
            rep.records.iter().filter(|r| r.flag == Flag::B).count(),
            1,
            "los ocho B contiguos fusionan en un run"
        );
    }

    #[test]
    fn integration_compare_sobre_fichero_no_reescribe_identicos() {
        // Segunda re-pasada idempotente sobre el mismo fichero: la primera
        // regenera (comparación off); la segunda, con compare, no escribe nada.
        let dir = std::env::temp_dir().join("regrow-compare-int");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img-cmp.bin");
        std::fs::write(&path, vec![0xABu8; 4 * SECTOR_SIZE]).unwrap();
        {
            let mut img = crate::source::FileImage::open_rw(&path).unwrap();
            let rep = run(&mut img, &fast_opts(RunMode::Regenerate, 0, 4), hooks_empty(), collect());
            assert_eq!(rep.stats.regenerated_ok, 4);
        }
        {
            let mut img = crate::source::FileImage::open_rw(&path).unwrap();
            let mut o = fast_opts(RunMode::Regenerate, 0, 4);
            o.compare = true;
            let rep = run(&mut img, &o, hooks_empty(), collect());
            assert_eq!(rep.stats.already_good, 4);
            assert_eq!(rep.stats.regenerated_ok, 0);
        }
        // el fichero sigue con su contenido
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.iter().all(|&b| b == 0xAB));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------- escaneo paralelo (RF-5) --

    /// Forma compartida por las fuentes del escaneo paralelo: `scan` no escribe,
    /// así que cada hebra abre su propia fuente sobre la misma información
    /// (cero mutación compartida: `Arc` de datos inmutables).
    struct Shape {
        sectors: u64,
        broken: HashSet<u64>,
        slow_ms: std::collections::HashMap<u64, u64>,
    }

    struct SharedMock {
        shape: std::sync::Arc<Shape>,
    }

    fn shape(
        sectors: u64,
        broken: &[u64],
        slow: impl IntoIterator<Item = (u64, u64)>,
    ) -> std::sync::Arc<Shape> {
        std::sync::Arc::new(Shape {
            sectors,
            broken: broken.iter().copied().collect(),
            slow_ms: slow.into_iter().collect(),
        })
    }

    /// Fábrica de fuentes independientes: cada hebra reabre la misma forma.
    fn shared_factory(
        sh: std::sync::Arc<Shape>,
    ) -> impl Fn() -> io::Result<Box<dyn SectorSource>> + Send + Sync + 'static {
        move || Ok(Box::new(SharedMock { shape: sh.clone() }) as Box<dyn SectorSource>)
    }

    impl SectorSource for SharedMock {
        fn sector_count(&self) -> u64 {
            self.shape.sectors
        }
        fn media(&self) -> MediaKind {
            MediaKind::Ssd
        }
        fn read_sector(&mut self, lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> io::Result<()> {
            if lba >= self.shape.sectors {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "fuera de rango"));
            }
            if let Some(ms) = self.shape.slow_ms.get(&lba) {
                std::thread::sleep(Duration::from_millis(*ms));
            }
            if self.shape.broken.contains(&lba) {
                return Err(io::Error::other("sector roto (simulación)"));
            }
            for b in buf.iter_mut() {
                *b = 0;
            }
            Ok(())
        }
        fn write_sector(&mut self, _lba: u64, _buf: &[u8; SECTOR_SIZE]) -> io::Result<()> {
            Err(io::Error::other("fuente de solo lectura: scan no escribe"))
        }
    }

    /// Opciones del escaneo continuo real: barrido bulk previo activado + hebras.
    fn scan_opts(end: u32, jobs: usize) -> EngineOptions {
        let mut o = fast_opts(RunMode::Scan, 0, end);
        o.prescan = true;
        o.jobs = jobs;
        o
    }

    fn runs_of(rep: &EngineReport) -> Vec<(u32, char, u32)> {
        rep.records
            .iter()
            .map(|r| (r.sector, r.flag.char(), r.run))
            .collect()
    }

    #[test]
    fn resolve_jobs_elige_por_medio_y_respeta_el_techo() {
        assert_eq!(MAX_JOBS, 4);
        // Sólido: 2 hebras por defecto; con flag, lo pedido hasta el techo.
        assert_eq!(resolve_jobs(MediaKind::Ssd, None).unwrap(), 2);
        assert_eq!(resolve_jobs(MediaKind::Ssd, Some(3)).unwrap(), 3);
        assert_eq!(resolve_jobs(MediaKind::Ssd, Some(9)).unwrap(), MAX_JOBS);
        // Mecánico o sin confirmar: mono-hilo SIEMPRE; pedir más se rechaza.
        assert_eq!(resolve_jobs(MediaKind::Hdd, None).unwrap(), 1);
        assert_eq!(resolve_jobs(MediaKind::Unknown, None).unwrap(), 1);
        assert_eq!(resolve_jobs(MediaKind::Hdd, Some(1)).unwrap(), 1);
        assert!(resolve_jobs(MediaKind::Hdd, Some(2)).is_err(), "mecánico jamás paralelo");
        assert!(
            resolve_jobs(MediaKind::Unknown, Some(4)).is_err(),
            "medio sin confirmar no se asume sólido"
        );
        assert!(resolve_jobs(MediaKind::Ssd, Some(0)).is_err(), "0 hebras no tiene sentido");
    }

    /// El escaneo paralelo es equivalente al secuencial registro a registro y
    /// contador a contador: mismos tramos B, mismos contadores, mismo borde L.
    #[test]
    fn scan_parallel_equivale_al_secuencial_registro_a_registro() {
        let sh = shape(3000, &[7, 1500, 2999], []);
        let opts = scan_opts(3000, 1);
        let mut solo = SharedMock { shape: sh.clone() };
        let seq = run(&mut solo, &opts, hooks_empty(), collect());
        assert!(!seq.aborted);

        for jobs in [1usize, 2, 3] {
            let o = scan_opts(3000, jobs);
            let rep = scan_parallel(shared_factory(sh.clone()), &o, hooks_empty(), collect());
            assert_eq!(runs_of(&rep), runs_of(&seq), "jobs={jobs} cambió los registros");
            assert_eq!(rep.stats, seq.stats, "jobs={jobs} cambió los contadores");
            assert!(!rep.aborted, "jobs={jobs} abortó sin motivo");
            assert_eq!(rep.last_sector, 2999);
            assert_eq!(rep.error, None);
        }
    }

    /// ESC/Ctrl+C a mitad de un escaneo paralelo: aborto limpio, records
    /// parciales válidos, sin `L`, y checkpoint guardado en el prefijo común.
    #[test]
    fn scan_parallel_abortado_deja_checkpoint_parcial_y_sin_l() {
        let slow: Vec<(u64, u64)> = (0..60_000u64).step_by(50).map(|s| (s, 3)).collect();
        let sh = shape(60_000, &[], slow);
        let o = scan_opts(60_000, 2);
        let mut commits: Vec<u32> = Vec::new();
        let mut ticks = 0usize;
        let mut prog = |last: u32, _s: &EngineStats| commits.push(last);
        let mut ui = |_c: &[Cell; GRID_CELLS], _s: &EngineStats, _sec: u32| -> bool {
            ticks += 1;
            ticks < 3 // el panel pide parar a los ~300 ms
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut prog as &mut dyn FnMut(u32, &EngineStats)),
            ui: Some(&mut ui as &mut dyn FnMut(&[Cell; GRID_CELLS], &EngineStats, u32) -> bool),
            journal: None,
        };
        let rep = scan_parallel(shared_factory(sh.clone()), &o, hooks, collect());
        assert!(rep.aborted, "el panel pidió parar y el escaneo debe abortar");
        assert_eq!(rep.error, None);
        assert_eq!(rep.records[0].flag.char(), 'S', "el histórico empieza igual");
        assert!(
            !rep.records.iter().any(|r| r.flag == Flag::L),
            "un pase abortado no declara borde final"
        );
        assert!(rep.stats.scanned > 0, "no quedó lo realmente escaneado");
        assert!(
            rep.stats.scanned < 60_000,
            "abortó tarde: {} sectores",
            rep.stats.scanned
        );
        assert!(rep.last_sector < 59_999);
        assert!(!commits.is_empty(), "el progreso parcial debe quedar guardado");
        assert!(
            commits.windows(2).all(|w| w[1] >= w[0]),
            "el checkpoint retrocedió: {:?}",
            commits
        );
        assert_eq!(
            *commits.last().unwrap(),
            rep.last_sector,
            "el reanudado arranca donde el reporte declara"
        );
    }

    /// Prefijo honesto: una hebra veloz jamás hace que el checkpoint declare
    /// como escaneado lo que la hebra lenta todavía no pasó.
    #[test]
    fn scan_parallel_comita_solo_el_prefijo_comun() {
        // 24 000 sectores en 2 hebras → tramos [0,12 288) y [12 288,24 000).
        // La hebra del tramo bajo se vuelve lenta a partir de 8192; la del alto
        // barre velocísimo y halla un malo en 13 000.
        let slow: Vec<(u64, u64)> = (8192u64..12_288).step_by(64).map(|s| (s, 40)).collect();
        let sh = shape(24_000, &[13_000], slow);
        let o = scan_opts(24_000, 2);
        let mut commits: Vec<u32> = Vec::new();
        let mut ticks = 0usize;
        let mut prog = |last: u32, _s: &EngineStats| commits.push(last);
        let mut ui = |_c: &[Cell; GRID_CELLS], _s: &EngineStats, _sec: u32| -> bool {
            ticks += 1;
            ticks < 3
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: Some(&mut prog as &mut dyn FnMut(u32, &EngineStats)),
            ui: Some(&mut ui as &mut dyn FnMut(&[Cell; GRID_CELLS], &EngineStats, u32) -> bool),
            journal: None,
        };
        let rep = scan_parallel(shared_factory(sh.clone()), &o, hooks, collect());
        assert!(rep.aborted);
        // La hebra veloz escaneó 13 000 y su registro es válido y se conserva…
        assert!(
            rep.records.iter().any(|r| r.sector == 13_000 && r.flag == Flag::B),
            "se perdió el malo hallado por la hebra veloz"
        );
        // …pero el checkpoint no cruzó a su tramo: la otra hebra no lo barrido.
        assert!(!commits.is_empty());
        assert!(
            commits.iter().all(|&c| c < 12_288),
            "el checkpoint cruzó el prefijo común: {:?}",
            commits
        );
        assert!(rep.last_sector < 12_288);
        assert_eq!(*commits.last().unwrap(), rep.last_sector);
        assert!(!rep.records.iter().any(|r| r.flag == Flag::L));
    }

    /// La barra final es la fusión por severidad de las barras de todas las
    /// hebras: lo malo manda sobre el avance ('█' no borra una 'B').
    #[test]
    fn scan_parallel_fusiona_la_barra_por_severidad() {
        let sh = shape(3000, &[1500], []);
        let o = scan_opts(3000, 2);
        let last = std::cell::RefCell::new([Cell::Empty; GRID_CELLS]);
        let rep = scan_parallel(shared_factory(sh.clone()), &o, hooks_empty(), |cells: &[Cell; GRID_CELLS]| {
            *last.borrow_mut() = *cells;
        });
        assert!(!rep.aborted);
        let grid = *last.borrow();
        // Celda global 25 = sectores 1500..1560 (span = 3000/50 = 60).
        assert_eq!(grid[25], Cell::Bad);
        assert_eq!(grid.iter().filter(|c| **c == Cell::Bad).count(), 1);
        assert!(
            grid.iter().all(|c| *c != Cell::Empty),
            "un escaneo completo no deja celdas en '░'"
        );
        assert_eq!(rep.stats.bad, 1);
    }

    #[test]
    fn merge_cells_conserva_lo_peor_en_cada_celda() {
        let mut dst = [Cell::Scan; GRID_CELLS];
        dst[3] = Cell::Band2;
        dst[7] = Cell::Bad;
        let mut src = [Cell::Empty; GRID_CELLS];
        src[0] = Cell::Scan;
        src[3] = Cell::Band1; // otra hebra la vio solo T1: no puede bajarla
        src[7] = Cell::Scan; // pasó después sin hallar nada: no borra la 'B'
        src[9] = Cell::Delay;
        merge_cells(&mut dst, &src);
        assert_eq!(dst[0], Cell::Scan);
        assert_eq!(dst[3], Cell::Band2, "una banda peor no puede bajar a T1");
        assert_eq!(dst[7], Cell::Bad, "'B' no se borra con un paso limpio");
        assert_eq!(dst[9], Cell::Delay);
    }

    // ------------------------------------------------ journal de resistencia --

    fn body_of(records: &[Record]) -> Vec<(u32, char, u32)> {
        let mut v: Vec<_> = records
            .iter()
            .filter(|r| r.flag != Flag::S && r.flag != Flag::L)
            .map(|r| (r.sector, r.flag.char(), r.run))
            .collect();
        v.sort();
        v
    }

    /// La cadencia del journal: con más de `JOURNAL_RECORDS` records cerrados la
    /// pasada vuelca más de una vez, y lo journalizado es EXACTAMENTE el cuerpo
    /// del reporte — ningún tramo quedó partido en dos registros que dirían menos
    /// de lo medido, y ningún borde (`S`/`L`) viaja al journal.
    #[test]
    fn journal_vuelca_lo_cerrado_y_jamas_parte_un_tramo() {
        let mut src = MockSource::new(3000);
        for sec in (0..3000u64).step_by(2) {
            src.broken.insert(sec);
        }
        let mut chunks: Vec<Vec<Record>> = Vec::new();
        let mut journal = |recs: &[Record]| chunks.push(recs.to_vec());
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: None,
            ui: None,
            journal: Some(&mut journal as &mut dyn FnMut(&[Record])),
        };
        let rep = run(&mut src, &fast_opts(RunMode::Scan, 0, 3000), hooks, collect());
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert!(
            chunks.len() >= 2,
            "con {total} records cerrados debe haber más de un vuelco (uno solo = todo en memoria)"
        );
        assert!(
            chunks.iter().all(|c| !c.is_empty()),
            "un vuelco vacío no cuesta nada pero tampoco significa nada"
        );
        assert!(
            chunks.iter().all(|c| c.len() <= JOURNAL_RECORDS),
            "un vuelco pasó la cadencia de {} records",
            JOURNAL_RECORDS
        );
        assert!(
            body_of(&rep.records).len() > JOURNAL_RECORDS,
            "el fixture no produce suficientes records para probar la cadencia"
        );
        let mut journaled: Vec<(u32, char, u32)> = chunks
            .iter()
            .flatten()
            .map(|r| (r.sector, r.flag.char(), r.run))
            .collect();
        journaled.sort();
        assert_eq!(
            journaled,
            body_of(&rep.records),
            "el journal perdió, duplicó o partió lo medido"
        );
    }

    /// En el escaneo paralelo los records de cada hebra viajan al hilo principal
    /// por el canal: un solo escritor del journal, cero interferencias sobre el
    /// mismo archivo entre hebras.
    #[test]
    fn scan_parallel_journaliza_los_records_de_todas_las_hebras() {
        let broken: Vec<u64> = (0..3000u64).step_by(2).collect();
        let sh = shape(3000, &broken, []);
        let o = scan_opts(3000, 3);
        let mut journaled: Vec<(u32, char, u32)> = Vec::new();
        let mut journal = |recs: &[Record]| {
            for r in recs {
                journaled.push((r.sector, r.flag.char(), r.run));
            }
        };
        let hooks = RunHooks {
            backup: None,
            monitor: None,
            progress: None,
            ui: None,
            journal: Some(&mut journal as &mut dyn FnMut(&[Record])),
        };
        let rep = scan_parallel(shared_factory(sh.clone()), &o, hooks, collect());
        assert!(!rep.aborted);
        journaled.sort();
        assert_eq!(
            journaled,
            body_of(&rep.records),
            "lo que el journal recibió no es lo que las hebras midieron"
        );
        assert!(journaled.len() > 100, "el fixture debe producir records reales");
    }

    // ---------- banco sintético: el guardián del rendimiento del barrido ----------
    // No corre en la suite normal (es lento y mueve 800 MiB). Se invoca con
    // `cargo test -- --ignored banco_sintetico`. Con `REGROW_BENCH_BANK` se
    // señala un banco ya creado; sin esa variable se crea en `build/bench/`,
    // que está fuera del versionado. Mide las tres rutas del barrido sobre el
    // MISMO contenido y exige lo que el motor promete: barrido bulk al menos
    // 2× sobre sector a sector, y escaneo paralelo muy por debajo de sector a
    // sector. De paso verifica que las tres rutas registran lo mismo sobre un
    // backend real (imagen de fichero), no solo sobre mocks.
    const BENCH_SECTORS: u32 = 1_638_400; // 800 MiB

    /// Ruta del banco: `REGROW_BENCH_BANK` o `build/bench/banco-800mb.raw`.
    fn bench_bank_path() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("REGROW_BENCH_BANK") {
            return std::path::PathBuf::from(p);
        }
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("build")
            .join("bench")
            .join("banco-800mb.raw")
    }

    /// Crea el banco (o lo re-crea si el tamaño no cuadra) con un contenido
    /// determinista: el mismo patrón en todas las corridas, para que dos
    /// medidas sean comparables.
    fn ensure_bench_bank(path: &std::path::Path, sectors: u32) {
        use std::io::Write;
        let want = sectors as u64 * SECTOR_SIZE as u64;
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.len() == want {
                return;
            }
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).expect("no se pudo crear el directorio del banco");
        }
        const BLOCK: usize = 65_536;
        let pattern: Vec<u8> = (0..BLOCK).map(|i| ((i * 167 + 31) % 251) as u8).collect();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .expect("no se pudo crear el banco");
        file.set_len(0).expect("no se pudo vaciar el banco");
        let mut left = want;
        while left > 0 {
            let k = (left as usize).min(BLOCK);
            file.write_all(&pattern[..k]).expect("no se pudo escribir el banco");
            left -= k as u64;
        }
        let _ = file.sync_all();
    }

    /// Barrido completo del banco con estas opciones; devuelve el tiempo real
    /// y el reporte (para comparar registros entre rutas).
    fn bench_barrido(path: &std::path::Path, opts: &EngineOptions) -> (Duration, EngineReport) {
        use crate::source::FileImage;
        let t = Instant::now();
        let rep = if opts.jobs > 1 {
            let p = path.to_path_buf();
            let factory = move || -> std::io::Result<Box<dyn SectorSource>> {
                Ok(Box::new(FileImage::open_ro(&p).expect("no se pudo abrir el banco")))
            };
            scan_parallel(factory, opts, hooks_empty(), collect())
        } else {
            let mut src = FileImage::open_ro(path).expect("no se pudo abrir el banco");
            run(&mut src, opts, hooks_empty(), collect())
        };
        assert_eq!(rep.error, None, "el barrido del banco reportó error");
        assert!(!rep.aborted, "el barrido del banco se abortó sin motivo");
        assert_eq!(
            rep.stats.scanned,
            (opts.end - opts.start) as u64,
            "el barrido del banco no cubrió el rango"
        );
        (t.elapsed(), rep)
    }

    /// Dos barridos seguidos del mismo banco: se reporta el SEGUNDO, con el
    /// contenido ya en caché de página — la comparación más dura para el bulk.
    fn bench_barrido_dos_veces(
        path: &std::path::Path,
        opts: &EngineOptions,
    ) -> (Duration, EngineReport) {
        let _ = bench_barrido(path, opts);
        bench_barrido(path, opts)
    }

    #[test]
    #[ignore = "banco sintético de 800 MiB: cargo test -- --ignored banco_sintetico"]
    fn banco_sintetico_barrido_bulk_y_paralelo_vs_sector() {
        let bank = bench_bank_path();
        ensure_bench_bank(&bank, BENCH_SECTORS);

        // Sector a sector: sin barrido bulk (la única ruta que mide retardo).
        let mut sin_barrido = EngineOptions::new(RunMode::Scan, 0, BENCH_SECTORS);
        sin_barrido.prescan = false;
        // Bulk: el barrido por defecto del CLI (bloques + prefetch), hebra única.
        let mut bulk_opts = EngineOptions::new(RunMode::Scan, 0, BENCH_SECTORS);
        bulk_opts.prescan = true;
        // Paralelo: el techo del motor sobre ese mismo barrido bulk.
        let mut par = bulk_opts.clone();
        par.jobs = MAX_JOBS;

        // Cada ruta corre dos veces y se reporta la segunda: la primera trae el
        // banco a caché, así que la medida comparada es la más favorable al
        // rival (sector a sector sobre fichero caliente).
        let (t_sas, rep_sas) = bench_barrido_dos_veces(&bank, &sin_barrido);
        let (t_bulk, rep_bulk) = bench_barrido_dos_veces(&bank, &bulk_opts);
        let (t_par, rep_par) = bench_barrido_dos_veces(&bank, &par);
        let (sas, bulk, par) = (t_sas.as_secs_f64(), t_bulk.as_secs_f64(), t_par.as_secs_f64());
        eprintln!(
            "banco {BENCH_SECTORS} sectores: sector a sector {sas:.2} s · bulk {bulk:.2} s · paralelo×{} {par:.2} s (bulk {:.1}× · paralelo {:.1}×)",
            MAX_JOBS,
            sas / bulk,
            sas / par
        );

        // Un banco íntegro se registra `S` … `L` y ninguna ruta debe declararlo
        // malo ni recuperado. Las banderas de latencia (T/U/V/X) NO se comparan:
        // sobre un fichero real dependen de la caché de la página y fluctúan.
        for (ruta, rep) in [("sector a sector", &rep_sas), ("bulk", &rep_bulk), ("paralelo", &rep_par)] {
            let bordes: Vec<(u32, char, u32)> = rep
                .records
                .iter()
                .filter(|r| matches!(r.flag, Flag::S | Flag::L))
                .map(|r| (r.sector, r.flag.char(), r.run))
                .collect();
            assert_eq!(
                bordes,
                vec![(0, 'S', 1), (BENCH_SECTORS - 1, 'L', 1)],
                "{ruta} no registró los bordes S … L del banco"
            );
            let tocados: Vec<(u32, char, u32)> = rep
                .records
                .iter()
                .filter(|r| matches!(r.flag, Flag::B | Flag::R))
                .map(|r| (r.sector, r.flag.char(), r.run))
                .collect();
            assert!(tocados.is_empty(), "{ruta} declaró malo o recuperado un banco sano: {tocados:?}");
        }

        assert!(
            t_bulk * 2 <= t_sas,
            "el barrido bulk debe dar al menos 2× sobre sector a sector: {bulk:.2} s vs {sas:.2} s"
        );
        assert!(
            t_par * 4 <= t_sas,
            "el escaneo paralelo debe quedar muy por debajo de sector a sector: {par:.2} s vs {sas:.2} s"
        );
    }
}
