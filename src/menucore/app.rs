//! Máquina de estados del menú (spec 006, RF-1/RF-3): el flujo
//! objetivo → (menú) → lanzamiento → ejecución → cierre como función pura
//! `next(state, key)`. Sin render, sin IO, sin crossterm: los dos renderers
//! (vivo y degradado) consumen ESTA misma máquina.
//!
//! Reglas del flujo que aquí son código:
//! - `[O]` alcanza el selector desde TODAS las pantallas; `q` sale desde
//!   todas (el checkpoint lo garantiza quien ejecuta, siempre antes de salir).
//! - Ninguna pantalla lanza lo que la CLI rechazaría: las † se piden aquí.
//! - El modo NO se recuerda: toda sesión arranca en simple.
//! - Transición que lanza una pasada no hace nada por sí sola: entrega la
//!   decisión y el ejecutor (renderer) hace checkpoint/thread según toque.

// Los dos renderers (bloques B/C) consumen esta máquina en el binario;
// hasta entonces solo la ejercitan los tests.
#![allow(dead_code)]

use std::path::PathBuf;

use super::model::{confirmacion_requerida, Confirmacion, ConfirmCtx, MediaInfo};

use crate::engine::RunMode;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Modo {
    Simple,
    Expert,
}

/// Acción del catálogo (los verbos que la interfaz puede lanzar).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Repair,     // escanear y reparar
    Scan,       // solo escanear
    Refresh,
    Regenerate, // regenerar rango (advertencias del original, sin palabra)
    Prescan,
    Speedtest,
    Rescue,     // † solo si la imagen destino ya existe
    Clone,      // † COPIAR
    Recover,
    Testwrite,  // † ESCRIBIR
    Sanitize,   // † BORRAR
    Surfmap,    // lanzamiento ligero (no pasa por EJECUCIÓN VIVA)
    Reanudar,   // desde DISKn.state detectado
    /// MEDIO: mandato selftest de smartctl (ligero, sin escritura de datos).
    Selftest(SelftestKind),
}

impl Action {
    pub fn from_run_mode(m: RunMode) -> Self {
        match m {
            RunMode::Repair => Action::Repair,
            RunMode::Scan => Action::Scan,
            RunMode::Refresh => Action::Refresh,
            RunMode::Regenerate => Action::Regenerate,
            RunMode::TestWrite => Action::Testwrite,
        }
    }

    /// Palabra † exigida ANTES de ejecutar (flujo §2) y su equivalente
    /// inglés; la interfaz acepta cualquiera de las dos, en cualquier caso.
    /// La decisión vive en `confirmacion_requerida`: aquí solo se lee la palabra.
    pub fn gate_word(&self) -> Option<(&'static str, &'static str)> {
        match confirmacion_requerida(*self, &ConfirmCtx::default()) {
            Confirmacion::Palabra { es, en } => Some((es, en)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Pasadas,
    Rescate,
    Forense,
    Mapas,
    Medio,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MapasItem {
    Stats,
    Diff,
    Export,
    Import,
    Annotate,
    Surfmap,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SmartItem {
    Smart,
    Selftest,
}

/// Qué self-test de SMART pide la pantalla MEDIO (son mandatos smartctl, no
/// modos del motor: jamás escriben datos).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelftestKind {
    Corto,
    Largo,
    Conveyance,
    Abortar,
}

/// Modo de recuperación elegido en el panel FORENSE · recover. Decide hasta
/// dónde llega el carving (el mismo `--carve` de la CLI); en ningún modo se
/// renombra, mueve o borra nada sobre el medio (RESCUE.md).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecoverMode {
    Metadatos, // metadatos guiados (default)
    Carving,   // tallado por firmas
    Ambos,     // metadatos + carving de relleno
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    Objetivo,
    HomeSimple,
    HomeExpert,
    Group(Group),
    Launch(Action),
    Run,
    Pause,
    Ajuste,
    /// Pantalla intermedia de un campo del panel AJUSTE (T29): menú de
    /// opciones para valores cerrados, entrada inline para valores libres.
    AjusteCampo(u8),
    Estado,
    DriveMap,
    Reanudar,
    Islotes,
    IslotesVentana,
    ViewerFs,
    ViewerMaps(MapasItem),
    ViewerSmart(SmartItem),
    /// Resumen al terminar una pasada: sin pendientes lleva al menú; con
    /// pendientes abre ISLOTES (M17).
    Cierre { pendientes: bool },
}

/// Tecla normalizada por el renderer (ratón y teclado llegan aquí igual).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    /// Número de una opción o de una fila de lista. `usize` (T43): con los
    /// 941 islotes reales del mapa de campo, `u8` recortaba «300» a una letra
    /// y dejaba media lista fuera de alcance hasta en el renderer plano.
    Num(usize),
    Char(char),
    Enter,
    Esc,
    /// T35 (RF-12): la terminal cambió de tamaño. No es una tecla del
    /// operador: la máquina no se mueve; el renderer repinta al nuevo tamaño.
    Resize,
}

/// Lo que la máquina sabe que quiere el operador cuando una pasada termina o se
/// interrumpe. El motor SIEMPRE escribe su checkpoint al abortar: lo único que
/// estas variantes deciden es adónde vuelve el menú.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PostPasada {
    /// La pasada terminó sola (o falló por su cuenta).
    Ninguna,
    /// El operador la detuvo: ESC, q, Ctrl+C o «salir» de la pausa.
    Abortada,
    /// Pausa → «cambiar rango»: checkpoint intacto, se reabre el lanzamiento.
    CambiarRango,
    /// Pausa → «cambiar modo de pasada»: checkpoint intacto, se vuelve a la lista.
    CambiarModo,
}

/// Qué se hizo con una pasada larga, dicho por quien la ejecutó. El texto de la
/// pasada viaja intacto (`notas`): la interfaz no reescribe el resumen del motor.
#[derive(Debug)]
pub struct PasadaVista {
    pub code: std::process::ExitCode,
    /// TODO el texto que la pasada produjo, en su orden.
    pub notas: Vec<String>,
    /// Filas del resumen con que cerró la pasada (desde sus contadores finales).
    pub resumen: Vec<String>,
    pub post: PostPasada,
}

/// Decisión pura que la máquina entrega al renderer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transition {
    /// Navegar dentro de la app (el estado ya cambió).
    Ir(Screen),
    /// Volver a la pantalla previa (pila).
    Volver,
    /// Lanzar pasada larga (el renderer arranca el motor de siempre).
    Ejecutar(Action),
    /// Lectura corta cuya pantalla ES el resultado (maps/fs/smart/surfmap).
    EjecutarLigero(Action),
    /// †: pedir palabra escrita; (esperada ES, equivalente EN).
    PedirPalabra { accion: Action, es: &'static str, en: &'static str },
    /// rescue: pregunta de sobrescritura SOLO si la imagen destino existe.
    PedirSobreescritura(Action),
    /// Objetivo: pedir ruta cruda o imagen explicita (`r`).
    PedirRuta,
    /// Terminar la pasada con checkpoint garantizado y volver al menú.
    TerminarCheckpoint,
    /// Salir de la app; el checkpoint se escribe ANTES de salir, siempre.
    Salir,
    /// Tecla sin efecto en esta pantalla.
    Nada,
}

/// checkpoint `DISKn.state` detectado (inyectado por el renderer desde
/// `state::list_pending`; aquí es solo dato).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pendiente {
    pub unit: u32,
    pub accion: Action,
}

/// islote del mapa (M17; inyectado por el renderer desde el mapfile).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Islote {
    pub start: u64,
    pub end: u64,
}

/// Ventana derivada de los islotes marcados (RF-9 · M17): coordenadas
/// absolutas de su envolvente sobre el mapa maestro (`--start/--end`) y el
/// ARTIFACTO de texto (`<maestro>.ventana.map` en español, `<maestro>.window.map`
/// en inglés — sufijo que sigue el idioma de la interfaz) con el que la pasada entra como
/// bisturí (semántica `--import-map`). La deriva el renderer, que es quien lee
/// el mapfile; la máquina solo la transporta del anuncio al lanzamiento. El
/// maestro interviene únicamente como lectura.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VentanaIslotes {
    /// Primer sector de la envolvente (inclusivo).
    pub start: u32,
    /// Último sector exclusivo.
    pub end: u32,
    /// Sectores de la envolvente: incluye el terreno sano que quede en medio.
    pub sectores: u64,
    /// Islotes que intervienen en la ventana.
    pub marcados: usize,
    /// Tramos pendientes que la pasada visitará DENTRO de la ventana: lo que el
    /// bisturí realmente recorre (la ventana es la envolvente, no la lista).
    pub tramos: usize,
    pub maestro: PathBuf,
    pub artefacto: PathBuf,
}

/// Ajuste global de la pasada (lo que el panel muestra ES lo que se aplica).
/// Se siembra desde la CLI (`desde_opts`) y el panel lo edita; ningún setter
/// acepta lo que la CLI rechazaría ni salta sus topes. Las puertas REALES
/// (qué puede activarse para este medio) las calcula `effective_options`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ajuste {
    pub bulk: usize, // 128 | 256 | 512 | 1024
    pub prefetch: bool,
    pub jobs: Option<usize>,
    pub sync: Option<crate::engine::SyncLevel>, // None = auto (decide el modo)
    pub compare: Option<bool>, // None = auto (la puerta la decide el motor)
    pub bloque: usize,     // rescue/clone (topes de --block/--retry)
    pub reintentos: u32,   // rescue/clone
    pub ventana: Option<(u64, u64)>,
}

impl Default for Ajuste {
    fn default() -> Self {
        Ajuste {
            bulk: 1024,
            prefetch: true,
            jobs: None,
            sync: None,
            compare: None,
            bloque: 128,
            reintentos: 3,
            ventana: None,
        }
    }
}

impl Ajuste {
    /// Semilla del panel: exactamente los valores que la CLI fijó para esta
    /// sesión («lo que ves es lo que se aplica», RF-5).
    pub fn desde_opts(o: &crate::CommonOpts) -> Ajuste {
        Ajuste {
            bulk: o.bulk.unwrap_or(1024),
            prefetch: !o.no_prefetch,
            jobs: o.jobs,
            sync: o.sync,
            compare: o.compare,
            bloque: o.block,
            reintentos: o.retries as u32,
            ventana: o.end.map(|e| (o.start as u64, e as u64)),
        }
    }
}

pub fn bulk_valido(n: usize) -> bool {
    matches!(n, 128 | 256 | 512 | 1024)
}

#[derive(Clone, Debug)]
pub struct AppState {
    pub screen: Screen,
    pub modo: Modo,
    pub objetivos: Vec<MediaInfo>,
    pub objetivo: usize, // índice en objetivos
    back: Vec<Screen>,
    pub ajuste: Ajuste,
    pub pendientes: Vec<Pendiente>,
    pub islotes: Vec<Islote>,
    pub marcados: Vec<usize>,
    /// Paginación de la lista de islotes (T43): página en curso (0-based) y
    /// filas de datos que caben en la pantalla. `islotes_filas = 0` significa
    /// «sin paginación»: el plano imprime la lista entera.
    pub islotes_pagina: usize,
    pub islotes_filas: usize,
    /// Qué dejó la última pasada cerrada (T43/T34): `Some(false)` = cerró sin
    /// pendientes (no hay daño que señalar), `Some(true)` = quedó daño, `None`
    /// = todavía no hubo pasada y no se puede afirmar nada.
    pub danos_registrados: Option<bool>,
    /// Ventana derivada de los islotes marcados, en trámite del anuncio al
    /// lanzamiento (la deriva el renderer; `None` = no hay ventana pendiente).
    pub ventana: Option<VentanaIslotes>,
    /// inyectado: la imagen destino de rescue YA existe ⇒ gate de pregunta
    pub destino_rescue_existe: bool,
    /// † pendiente tras PedirPalabra
    confirmacion: Option<(Action, &'static str, &'static str)>,
    pub reanudar_unit: Option<u32>,
    /// pasada larga en curso (la pausa la usa para cambiar rango/modo)
    pub ejecutando: Option<Action>,
    /// modo elegido en el lanzamiento de speedtest (false = lineal, true = seek)
    pub speed_seek: bool,
    /// modo elegido en el lanzamiento de recover (default: metadatos guiados)
    pub recover_mode: RecoverMode,
    /// tecla sin papel en la pantalla en curso (T41): el renderer la consume
    /// con `take_aviso_bad` y la traduce en un aviso visible (campo C: el
    /// silencio ante el tropiezo era el defecto)
    pub aviso_bad: bool,
    /// «cambiar rango» prometido por la pausa (T33, opción 3): el siguiente
    /// lanzamiento pregunta el rango directamente, con el cursor de reanudación
    /// como default de la respuesta vacía
    pub reprogramar_rango: bool,
}

impl AppState {
    /// Toda sesión: primero OBJETIVO, y el menú siempre abre en SIMPLE.
    pub fn nuevo(objetivos: Vec<MediaInfo>, pendientes: Vec<Pendiente>) -> Self {
        AppState {
            screen: Screen::Objetivo,
            modo: Modo::Simple,
            objetivos,
            objetivo: 0,
            back: vec![Screen::HomeSimple],
            ajuste: Ajuste::default(),
            pendientes,
            islotes: Vec::new(),
            marcados: Vec::new(),
            islotes_pagina: 0,
            islotes_filas: 0,
            danos_registrados: None,
            ventana: None,
            destino_rescue_existe: false,
            confirmacion: None,
            reanudar_unit: None,
            ejecutando: None,
            speed_seek: false,
            recover_mode: RecoverMode::Metadatos,
            aviso_bad: false,
            reprogramar_rango: false,
        }
    }

    pub fn objetivo_actual(&self) -> Option<&MediaInfo> {
        self.objetivos.get(self.objetivo)
    }

    /// Tecla sin papel en la pantalla en curso (T41): Nada + marca de aviso.
    /// Enter jamás es tropiezo (la gramática lo acepta en varias pantallas);
    /// Resize ni llega aquí (transversal arriba).
    fn invalida(&mut self, key: Key) -> Transition {
        if key != Key::Enter {
            self.aviso_bad = true;
        }
        Transition::Nada
    }

    /// El renderer consume la marca tras cada tecla de menú y la traduce en
    /// `View::nota` — visible también bajo la repintada viva (T41).
    pub fn take_aviso_bad(&mut self) -> bool {
        std::mem::take(&mut self.aviso_bad)
    }

    /// Ponerse en la casa del modo actual sin pila (lo usa el renderer
    /// degradado al entrar con objetivo prefijado y al degradar cierre).
    pub fn ir_a_casa(&mut self) {
        self.back.clear();
        self.screen = home_of(self.modo);
    }

    pub fn ir(&mut self, s: Screen) -> Transition {
        self.back.push(self.screen);
        self.screen = s;
        Transition::Ir(s)
    }

    fn volver(&mut self) -> Transition {
        match self.back.pop() {
            Some(s) => {
                self.screen = s;
                Transition::Volver
            }
            // pila vacía (defensivo): volver al menú del modo actual
            None => {
                let home = home_of(self.modo);
                self.screen = home;
                Transition::Ir(home)
            }
        }
    }

    /// Respuesta a una † pendiente: la palabra esperada (ES o EN) ejecuta;
    /// cualquier otra cosa deja la puerta cerrada.
    pub fn confirmar(&mut self, texto: &str) -> Transition {
        let t = texto.trim().to_uppercase();
        if let Some((a, es, en)) = self.confirmacion {
            if t == es || t == en {
                self.confirmacion = None;
                self.ejecutando = Some(a);
                return Transition::Ejecutar(a);
            }
        }
        Transition::Nada
    }

    /// Respuesta a PedirSobreescritura (rescue con destino existente).
    pub fn confirmar_sobreescritura(&mut self, yes: bool) -> Transition {
        if yes {
            self.ejecutando = Some(Action::Rescue);
            Transition::Ejecutar(Action::Rescue)
        } else {
            Transition::Nada
        }
    }

    /// Decisión de lanzar una pasada larga: registra qué está en curso
    /// (la pausa lo necesita para ofrecer cambiar rango/modo).
    fn lanzar(&mut self, a: Action) -> Transition {
        self.ejecutando = Some(a);
        self.confirmacion = None;
        // T33: la promesa de reprogramar rango es de UNA vuelta; un lanzamiento
        // limpio no la hereda.
        self.reprogramar_rango = false;
        Transition::Ejecutar(a)
    }

    /// El motor terminó: la pantalla pasa a CIERRE, que decide el destino.
    pub fn fin_pasada(&mut self, pendientes: bool) -> Transition {
        // T34: el cierre deja constancia de lo que la pasada registró, porque
        // ISLOTES tiene que poder decir «no hay daño registrado» en lugar de
        // pedir un --map que nadie pidió.
        self.danos_registrados = Some(pendientes);
        let s = Screen::Cierre { pendientes };
        self.screen = s;
        Transition::Ir(s)
    }

    /// Salida de la pausa durante una pasada larga. El checkpoint YA lo escribió
    /// el motor al abortar; lo que la pausa elige es adónde vuelve el menú SIN
    /// perder la acción en curso (cambiar rango) ni obligar a rehacer la cola
    /// (cambiar modo). `None` = que decida el cierre de la pasada.
    pub fn pausa_salida(&mut self, post: PostPasada) -> Option<Transition> {
        match post {
            PostPasada::CambiarRango => match self.ejecutando {
                Some(a) => {
                    // T33: la opción 3 promete CAMBIAR el rango: se marca la
                    // promesa y el lanzamiento la pregunta con el cursor por default.
                    self.reprogramar_rango = true;
                    let s = Screen::Launch(a);
                    if self.screen == s {
                        // El menú ya estaba en este lanzamiento: NO se duplica en
                        // la pila (si no, Esc devolvería al mismo lanzamiento
                        // para siempre).
                        self.screen = s;
                        Some(Transition::Ir(s))
                    } else {
                        Some(self.ir(s))
                    }
                }
                None => None,
            },
            PostPasada::CambiarModo => {
                let s = Screen::Group(Group::Pasadas);
                if self.screen == s {
                    Some(Transition::Ir(s))
                } else {
                    Some(self.ir(s))
                }
            }
            PostPasada::Ninguna | PostPasada::Abortada => None,
        }
    }

    /// Ajuste: valor bulk solo se acepta si es de la lista del motor.
    pub fn set_bulk(&mut self, n: usize) -> bool {
        if bulk_valido(n) {
            self.ajuste.bulk = n;
            true
        } else {
            false
        }
    }

    /// prefetch: libre (el aviso de que en secuencial sano no gana es del
    /// motor; aquí solo se declara la intención).
    pub fn set_prefetch(&mut self, on: bool) {
        self.ajuste.prefetch = on;
    }

    /// jobs: la puerta es la DETECCIÓN de sólido (el mismo rechazo que el
    /// `--jobs` de la CLI); con sólido, el techo es MAX_JOBS (jobs_decision).
    pub fn set_jobs(&mut self, n: usize, solido: bool) -> bool {
        if !solido {
            return false;
        }
        self.ajuste.jobs = Some(n.min(crate::engine::MAX_JOBS));
        true
    }

    /// durabilidad: los niveles que acepta `--sync`; None = auto del modo.
    pub fn set_sync(&mut self, nivel: Option<crate::engine::SyncLevel>) {
        self.ajuste.sync = nivel;
    }

    /// verificación (compara tras reescribir): auto|on|off, como `--compare`.
    pub fn set_compare(&mut self, on: Option<bool>) {
        self.ajuste.compare = on;
    }

    /// bloque de la fase directa: los topes de `--block` (1..=65536).
    pub fn set_bloque(&mut self, n: usize) {
        self.ajuste.bloque = n.clamp(1, 65536);
    }

    /// reintentos por sector: los topes de `--retry` (1..=255).
    pub fn set_reintentos(&mut self, n: u32) {
        self.ajuste.reintentos = n.clamp(1, 255);
    }

    /// ventana de la pasada, validada contra el mapa: fin dentro de él y
    /// tras el inicio; (None, None) = mapa completo.
    pub fn set_ventana(&mut self, start: Option<u64>, end: Option<u64>, dominio: u64) -> bool {
        match (start, end) {
            (None, None) => {
                self.ajuste.ventana = None;
                true
            }
            (Some(s), Some(e)) if s < e && e <= dominio => {
                self.ajuste.ventana = Some((s, e));
                true
            }
            _ => false,
        }
    }

    /// Islotes: marcar/desmarcar (el número de la lista, 1-based).
    pub fn marcar_islote(&mut self, n: usize) -> bool {
        if n >= 1 && n <= self.islotes.len() {
            let i = n - 1;
            match self.marcados.iter().position(|m| *m == i) {
                Some(p) => {
                    self.marcados.remove(p);
                }
                None => self.marcados.push(i),
            }
            true
        } else {
            false
        }
    }

    /// cuántas filas de datos caben en la pantalla (lo dice el renderer, que
    /// es el único que conoce el tamaño de la terminal; 0 = sin paginación).
    pub fn ajustar_islotes(&mut self, filas: usize) {
        self.islotes_filas = filas;
        let tope = self.islotes_paginas().saturating_sub(1);
        self.islotes_pagina = self.islotes_pagina.min(tope);
    }

    /// Páginas de la lista (ceil). Sin paginación hay una sola página.
    pub fn islotes_paginas(&self) -> usize {
        if self.islotes_filas == 0 {
            return 1;
        }
        self.islotes.len().div_ceil(self.islotes_filas)
    }

    /// Lleva la página a la fila `i` (0-based) para que el ■ se vea (T43).
    fn islotes_ir_a(&mut self, i: usize) {
        if self.islotes_filas == 0 {
            return;
        }
        self.islotes_pagina = i / self.islotes_filas;
        let tope = self.islotes_paginas().saturating_sub(1);
        self.islotes_pagina = self.islotes_pagina.min(tope);
    }

    fn islotes_pagina_ve(&mut self, delta: isize) {
        if self.islotes_filas == 0 {
            return;
        }
        let tope = self.islotes_paginas().saturating_sub(1) as isize;
        let nueva = (self.islotes_pagina as isize + delta).clamp(0, tope);
        self.islotes_pagina = nueva as usize;
    }

    pub fn next(&mut self, key: Key) -> Transition {        use Screen::{
            Ajuste, AjusteCampo, Cierre, DriveMap, Estado, HomeExpert, HomeSimple, Islotes,
            IslotesVentana, Launch, Objetivo, Pause, Reanudar, Run, ViewerFs, ViewerMaps,
            ViewerSmart,
        };
        // T41: la marca de tropiezo (aviso_bad) vive un solo tecleo; toda
        // lectura nueva la limpia y el renderer la consume tras este next.
        self.aviso_bad = false;
        // Transversales (flujo §4): q sale desde todas; O alcanza el selector
        // desde todas; E cambia de modo salvo mientras hay pasada en curso.
        if key == Key::Resize {
            // T35 (RF-12): un resize jamás mueve la máquina — Nada ordena repintar.
            return Transition::Nada;
        }
        if matches!(key, Key::Char('q') | Key::Char('Q')) {
            return Transition::Salir;
        }
        if key == Key::Char('o') && self.screen != Objetivo {
            return self.ir(Objetivo);
        }
        if key == Key::Char('e') {
            match self.screen {
                Run | Pause => return Transition::Nada,
                _ => {
                    self.modo = match self.modo {
                        Modo::Simple => Modo::Expert,
                        Modo::Expert => Modo::Simple,
                    };
                    self.confirmacion = None;
                    return self.ir(home_of(self.modo));
                }
            }
        }
        match self.screen {
            Objetivo => match key {
                Key::Num(n) if n >= 1 && n <= self.objetivos.len() => {
                    self.objetivo = n - 1;
                    self.volver()
                }
                Key::Char('r') => Transition::PedirRuta,
                Key::Esc => self.volver(),
                _ => Transition::Nada,
            },
            HomeSimple => match key {
                // T36: en la raíz no hay a dónde «volver»; ESC sale limpio,
                // como `q`/`0`. Antes caía en invalida y el plano se quejaba.
                Key::Esc => Transition::Salir,
                Key::Num(1) => self.ir(Launch(Action::Repair)),
                Key::Num(2) => self.ir(Launch(Action::Scan)),
                Key::Num(3) => self.ir(Launch(Action::Regenerate)),
                Key::Num(4) => self.ir(Estado),
                Key::Num(5) => self.ir(Reanudar),
                Key::Num(9) => {
                    self.modo = Modo::Expert;
                    self.ir(HomeExpert)
                }
                Key::Num(0) => Transition::Salir,
                _ => self.invalida(key),
            },
            HomeExpert => match key {
                Key::Esc => Transition::Salir, // T36: raíz ⇒ salida limpia
                Key::Num(1) => self.ir(Screen::Group(Group::Pasadas)),
                Key::Num(2) => self.ir(Screen::Group(Group::Rescate)),
                Key::Num(3) => self.ir(Screen::Group(Group::Forense)),
                Key::Num(4) => self.ir(Screen::Group(Group::Mapas)),
                Key::Num(5) => self.ir(Screen::Group(Group::Medio)),
                Key::Num(6) => self.ir(Ajuste),
                Key::Num(7) => self.ir(Islotes),
                Key::Num(9) => {
                    self.modo = Modo::Simple;
                    self.ir(HomeSimple)
                }
                Key::Num(0) => Transition::Salir,
                _ => self.invalida(key),
            },
            Screen::Group(g) => match key {
                Key::Esc => self.volver(),
                Key::Num(n) => match (g, n) {
                    (Group::Pasadas, 1) => self.ir(Launch(Action::Scan)),
                    (Group::Pasadas, 2) => self.ir(Launch(Action::Repair)),
                    (Group::Pasadas, 3) => self.ir(Launch(Action::Refresh)),
                    (Group::Pasadas, 4) => self.ir(Launch(Action::Regenerate)),
                    (Group::Pasadas, 5) => self.ir(Launch(Action::Prescan)),
                    (Group::Pasadas, 6) => self.ir(Launch(Action::Speedtest)),
                    (Group::Rescate, 1) => self.ir(Launch(Action::Rescue)),
                    (Group::Rescate, 2) => self.ir(Launch(Action::Clone)),
                    (Group::Forense, 1) => self.ir(ViewerFs),
                    (Group::Forense, 2) => self.ir(Launch(Action::Recover)),
                    (Group::Mapas, 1) => self.ir(ViewerMaps(MapasItem::Stats)),
                    (Group::Mapas, 2) => self.ir(ViewerMaps(MapasItem::Diff)),
                    (Group::Mapas, 3) => self.ir(ViewerMaps(MapasItem::Export)),
                    (Group::Mapas, 4) => self.ir(ViewerMaps(MapasItem::Import)),
                    (Group::Mapas, 5) => self.ir(ViewerMaps(MapasItem::Annotate)),
                    (Group::Mapas, 6) => self.ir(ViewerMaps(MapasItem::Surfmap)),
                    (Group::Medio, 1) => self.ir(ViewerSmart(SmartItem::Smart)),
                    (Group::Medio, 2) => self.ir(ViewerSmart(SmartItem::Selftest)),
                    (Group::Medio, 3) => self.ir(Launch(Action::Testwrite)),
                    (Group::Medio, 4) => self.ir(Launch(Action::Sanitize)),
                    _ => self.invalida(key),
                },
                _ => self.invalida(key),
            },
            Launch(a) => match key {
                Key::Enter => match confirmacion_requerida(
                    a,
                    &ConfirmCtx {
                        destino_existe: self.destino_rescue_existe,
                    },
                ) {
                    Confirmacion::Palabra { es, en } => {
                        self.confirmacion = Some((a, es, en));
                        Transition::PedirPalabra { accion: a, es, en }
                    }
                    Confirmacion::Sobrescribir => Transition::PedirSobreescritura(a),
                    // advertencias (regen-rango, rescue nuevo) y el resto: se LEEN
                    // en el panel; no hay palabra que teclear
                    _ => self.lanzar(a),
                },
                Key::Esc => {
                    self.confirmacion = None;
                    self.volver()
                }
                // speedtest: las teclas de modo solo eligen (no ejecutan nada)
                Key::Char('s') if a == Action::Speedtest => {
                    self.speed_seek = true;
                    Transition::Nada
                }
                Key::Char('l') if a == Action::Speedtest => {
                    self.speed_seek = false;
                    Transition::Nada
                }
                // recover: m/c/a eligen hasta dónde llega el carving (el mismo
                // --carve de la CLI); ninguna de ellas ejecuta por sí sola
                Key::Char('m') if a == Action::Recover => {
                    self.recover_mode = RecoverMode::Metadatos;
                    Transition::Nada
                }
                Key::Char('c') if a == Action::Recover => {
                    self.recover_mode = RecoverMode::Carving;
                    Transition::Nada
                }
                Key::Char('a') if a == Action::Recover => {
                    self.recover_mode = RecoverMode::Ambos;
                    Transition::Nada
                }
                // T41: en LAUNCH solo tienen papel Enter/Esc/o y las teclas de
                // elección del propio panel (s/l, m/c/a). Un «y» suelto (el
                // tropiezo del campo) merece el aviso, no silencio.
                _ => self.invalida(key),
            },
            Run => match key {
                Key::Char('p') => self.ir(Pause),
                // Esc: checkpoint ≤60 s garantizado y al menú (flujo §2)
                Key::Esc => {
                    self.ejecutando = None;
                    self.confirmacion = None;
                    self.back.clear();
                    self.screen = home_of(self.modo);
                    Transition::TerminarCheckpoint
                }
                _ => Transition::Nada,
            },
            Pause => match key {
                Key::Num(1) | Key::Esc => self.volver(),
                Key::Num(2) => self.ir(DriveMap),
                Key::Num(3) => match self.ejecutando {
                    Some(a) => self.ir(Launch(a)), // cambiar rango, mantiene checkpoint
                    None => Transition::Nada,
                },
                Key::Num(4) => self.ir(Screen::Group(Group::Pasadas)), // cambiar modo de pasada
                Key::Num(5) => Transition::Salir, // checkpoint primero, siempre
                _ => Transition::Nada,
            },
            Ajuste => match key {
                Key::Esc => self.volver(),
                // la edición de valores es del ajuste puro (set_bulk & Cía.),
                // no de la navegación
                _ => Transition::Nada,
            },
            AjusteCampo(_) => match key {
                // el subpanel devuelve SIEMPRE al panel AJUSTE; la aplicación
                // de valores es del ajuste puro, no de la navegación (T29)
                Key::Esc => self.volver(),
                _ => Transition::Nada,
            },
            Estado | DriveMap | IslotesVentana | ViewerFs | ViewerMaps(_) | ViewerSmart(_) => {
                match key {
                    Key::Esc => self.volver(),
                    _ if self.screen == IslotesVentana && key == Key::Enter => {
                        // El anuncio de la ventana derivada se CONFIRMA en el
                        // panel de LANZAMIENTO (flujo §1: ningún atajo salta ese
                        // panel, que es donde se ven las puertas reales).
                        self.ir(Screen::Launch(Action::Regenerate))
                    }
                    _ if self.screen == ViewerMaps(MapasItem::Surfmap) && key == Key::Enter => {
                        Transition::EjecutarLigero(Action::Surfmap)
                    }
                    // MEDIO · selftest: la letra manda un mandato smartctl
                    // (registro + iniciar/abortar); la pantalla es el resultado.
                    Key::Char(c) if self.screen == ViewerSmart(SmartItem::Selftest) => {
                        match c {
                            'c' => Transition::EjecutarLigero(Action::Selftest(SelftestKind::Corto)),
                            'l' => Transition::EjecutarLigero(Action::Selftest(SelftestKind::Largo)),
                            'v' => Transition::EjecutarLigero(Action::Selftest(SelftestKind::Conveyance)),
                            'a' => Transition::EjecutarLigero(Action::Selftest(SelftestKind::Abortar)),
                            _ => Transition::Nada,
                        }
                    }
                    _ => Transition::Nada,
                }
            }
            Reanudar => match key {
                Key::Num(n) if n >= 1 && n <= self.pendientes.len() => {
                    self.reanudar_unit = Some(self.pendientes[n - 1].unit);
                    self.ir(Launch(Action::Reanudar))
                }
                Key::Esc => self.volver(),
                _ => self.invalida(key),
            },
            Islotes => match key {
                Key::Num(n) => {
                    // marcar/desmarcar es toggle; la pantalla no cambia. Con
                    // lista paginada la página salta a la fila marcada para
                    // que el ■ quede a la vista (T43).
                    if self.marcar_islote(n) {
                        self.islotes_ir_a(n - 1);
                        Transition::Nada
                    } else {
                        self.invalida(key)
                    }
                }
                Key::Char('l') => self.ir(IslotesVentana),
                // T43: la lista cabida en pantalla se recorre con páginas
                // honestas (se agotan en los extremos, jamás rodean).
                Key::Char('n') => {
                    self.islotes_pagina_ve(1);
                    Transition::Nada
                }
                Key::Char('p') => {
                    self.islotes_pagina_ve(-1);
                    Transition::Nada
                }
                Key::Esc => self.volver(),
                _ => Transition::Nada,
            },
            Cierre { pendientes } => match key {
                Key::Enter | Key::Esc => {
                    if pendientes {
                        // El cierre con pendientes abre ISLOTES SOBRE LA CASA: la
                        // cadena de lanzamiento que terminó (islotes → ventana →
                        // lanzamiento) queda atrás. Si el cierre se queda en la
                        // pila, Esc desde ISLOTES devuelve al mismo cierre y
                        // cierre↔islotes se persiguen sin salida al menú.
                        self.back = vec![home_of(self.modo)];
                        self.screen = Islotes;
                        Transition::Ir(Islotes)
                    } else {
                        self.ejecutando = None;
                        self.ir(home_of(self.modo))
                    }
                }
                _ => Transition::Nada,
            },
        }
    }
}

/// Pulso de ratón normalizado por el renderer (solo el botón izquierdo
/// tiene paridad; lo demás se ignora).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MouseTap {
    pub col: u16,
    pub row: u16,
}

/// Layout del frame pintado: las filas de SU cuerpo (ya envueltas, tal y
/// como salieron a la terminal) y la fila de terminal donde empieza el
/// cuerpo (el borde superior ocupa la 0).
#[derive(Clone, Debug)]
pub struct FrameLayout {
    pub body: Vec<String>,
    pub body_top: u16,
}

/// Click ≡ tecla (RF-3): una pulsación sobre una fila de opción numerada
/// equivale a la tecla de esa opción. Una fila de opción es `N.` al
/// principio (con o sin marca de selección ▶, ■ o □). Cualquier otra fila
/// —títulos, frases con números como «10.5 Gb» o «128/256», o
/// continuaciones de envoltura— no es clicable: NINGÚN flujo requiere
/// ratón, el teclado siempre basta.
pub fn from_mouse(ev: &MouseTap, layout: &FrameLayout) -> Option<Key> {
    let body_row = (ev.row >= layout.body_top).then(|| ev.row - layout.body_top)? as usize;
    let raw = layout.body.get(body_row)?.trim();
    // la marca de selección (▶) y la de islote marcado (■/□) van ANTES del nº:
    // no dejan de ser una fila de opción por llevarla
    let t = raw.trim_start_matches(['▶', '■', '□']).trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &t[digits.len()..];
    // `N.` seguido de espacio o fin de fila; «10.5» o «128/256» no cuentan
    if after != "." && !after.starts_with(". ") {
        return None;
    }
    Some(Key::Num(digits.parse().ok()?))
}

fn home_of(m: Modo) -> Screen {
    match m {
        Modo::Simple => Screen::HomeSimple,
        Modo::Expert => Screen::HomeExpert,
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::Objective;
    use super::*;
    use std::path::PathBuf;

    fn ficha_img(name: &str) -> MediaInfo {
        let p = PathBuf::from(name);
        MediaInfo {
            objective: Objective::Image(p.clone()),
            path: p,
            label: name.to_string(),
            sectors: Some(64),
            media: crate::source::MediaKind::Unknown,
            resumable: false,
        }
    }

    fn ficha_raw(name: &str) -> MediaInfo {
        let p = PathBuf::from(name);
        MediaInfo {
            objective: Objective::Raw(p.clone()),
            path: p,
            label: name.to_string(),
            sectors: Some(1000),
            media: crate::source::MediaKind::Hdd,
            resumable: true,
        }
    }

    fn app() -> AppState {
        AppState::nuevo(vec![ficha_raw("/dev/rdisk9"), ficha_img("fase3.img")], vec![])
    }

    #[test]
    fn entrada_objetivo_y_menu_simple_sin_recordar() {
        let mut a = app();
        assert_eq!(a.screen, Screen::Objetivo, "toda sesión abre en OBJETIVO");
        assert_eq!(a.modo, Modo::Simple, "el modo no se recuerda: simple");
        // `r` pide ruta explicita (desde el propio selector)
        assert_eq!(a.next(Key::Char('r')), Transition::PedirRuta);
        // elegir el segundo objetivo con su número y volver
        assert_eq!(a.next(Key::Num(2)), Transition::Volver);
        assert_eq!(a.objetivo, 1);
        assert_eq!(a.objetivo_actual().unwrap().label, "fase3.img");
        assert_eq!(a.screen, Screen::HomeSimple);
        // Esc también vuelve
        let mut b = app();
        assert_eq!(b.next(Key::Esc), Transition::Volver);
        assert_eq!(b.screen, Screen::HomeSimple);
        // q sale incluso desde el propio selector
        assert_eq!(app().next(Key::Char('q')), Transition::Salir);
    }

    #[test]
    fn simple_lanza_repair_scan_y_regen_sin_palabra() {
        let mut a = app();
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::Launch(Action::Repair)));
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Repair));
        // regen-rango: advertencias sí, palabra NO (no es †)
        let mut a = app();
        a.screen = Screen::HomeSimple;
        a.next(Key::Num(3));
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Regenerate));
        // Esc desde lanzamiento vuelve al menú
        let mut a = app();
        a.screen = Screen::HomeSimple;
        a.next(Key::Num(2));
        assert_eq!(a.next(Key::Esc), Transition::Volver);
        assert_eq!(a.screen, Screen::HomeSimple);
    }

    #[test]
    fn cambiar_rango_en_la_pausa_deja_la_promesa_de_preguntar_el_rango() {
        // T33: la opción 3 de la pausa promete CAMBIAR el rango; la promesa viaja
        // al siguiente lanzamiento y un lanzamiento limpio no la hereda.
        let mut a = app();
        a.screen = Screen::HomeSimple;
        a.next(Key::Num(2));
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Scan));
        assert!(!a.reprogramar_rango);
        a.pausa_salida(PostPasada::CambiarRango);
        assert!(a.reprogramar_rango, "la pausa deja la promesa de preguntar el rango");
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Scan));
        assert!(!a.reprogramar_rango, "lanzamiento limpio: promesa consumida");
    }

    #[test]
    fn esc_en_la_raiz_sale_limpio() {
        // T36: en casa/experto ESC caía en invalida y el plano se quejaba con
        // «invalid option». Ahora sale como q/0: la raíz no tiene a dónde volver.
        let mut a = app();
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Esc), Transition::Salir);
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Esc), Transition::Salir);
        assert!(!a.take_aviso_bad(), "salir por ESC jamás termina en queja");
    }

    #[test]
    fn simple_experto_ida_y_vuelta_y_salir() {
        let mut a = app();
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Num(9)), Transition::Ir(Screen::HomeExpert));
        assert_eq!(a.modo, Modo::Expert);
        assert_eq!(a.next(Key::Char('e')), Transition::Ir(Screen::HomeSimple));
        assert_eq!(a.modo, Modo::Simple);
        // 0 sale desde ambas casas; q también
        assert_eq!(a.next(Key::Num(0)), Transition::Salir);
        let mut b = app();
        b.screen = Screen::HomeExpert;
        assert_eq!(b.next(Key::Char('q')), Transition::Salir);
    }

    #[test]
    fn puertas_palabra_clon_testwrite_sanitize() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Clone);
        assert_eq!(
            a.next(Key::Enter),
            Transition::PedirPalabra { accion: Action::Clone, es: "COPIAR", en: "COPY" }
        );
        // palabra equivocada: no ejecuta y la † sigue pendiente
        assert_eq!(a.confirmar("sí"), Transition::Nada);
        // en cualquier idioma y en minúsculas vale
        assert_eq!(a.confirmar("copiar"), Transition::Ejecutar(Action::Clone));
        assert_eq!(a.confirmar("COPY"), Transition::Nada, "ya no hay † pendiente");

        let mut a = app();
        a.screen = Screen::Launch(Action::Testwrite);
        assert_eq!(a.next(Key::Enter), Transition::PedirPalabra { accion: Action::Testwrite, es: "ESCRIBIR", en: "WRITE" });
        let mut a = app();
        a.screen = Screen::Launch(Action::Sanitize);
        assert_eq!(a.next(Key::Enter), Transition::PedirPalabra { accion: Action::Sanitize, es: "BORRAR", en: "ERASE" });
    }

    #[test]
    fn rescue_pregunta_solo_si_el_destino_ya_existe() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Rescue);
        a.destino_rescue_existe = false;
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Rescue));

        let mut a = app();
        a.screen = Screen::Launch(Action::Rescue);
        a.destino_rescue_existe = true;
        assert_eq!(a.next(Key::Enter), Transition::PedirSobreescritura(Action::Rescue));
        assert_eq!(a.confirmar_sobreescritura(false), Transition::Nada);
        assert_eq!(a.confirmar_sobreescritura(true), Transition::Ejecutar(Action::Rescue));
    }

    /// Llegar (O) y salir (q) desde TODAS las pantallas, y el retorno de O.
    /// (Objetivo se prueba aparte: él ES la pantalla de selección.)
    #[test]
    fn o_y_q_desde_todas_las_pantallas() {
        let todas = [
            Screen::HomeSimple,
            Screen::HomeExpert,
            Screen::Group(Group::Pasadas),
            Screen::Group(Group::Rescate),
            Screen::Group(Group::Forense),
            Screen::Group(Group::Mapas),
            Screen::Group(Group::Medio),
            Screen::Launch(Action::Scan),
            Screen::Ajuste,
            Screen::AjusteCampo(1),
            Screen::Estado,
            Screen::DriveMap,
            Screen::Reanudar,
            Screen::Islotes,
            Screen::IslotesVentana,
            Screen::ViewerFs,
            Screen::ViewerMaps(MapasItem::Stats),
            Screen::ViewerSmart(SmartItem::Smart),
            Screen::Cierre { pendientes: true },
        ];
        for s in todas {
            let mut a = app();
            a.screen = s;
            assert_eq!(a.next(Key::Char('q')), Transition::Salir, "q sale desde {s:?}");
            a.screen = s;
            assert_eq!(a.next(Key::Char('o')), Transition::Ir(Screen::Objetivo), "O alcanza objetivo desde {s:?}");
            // elegir objetivo ⇒ volver a la pantalla previa
            a.next(Key::Num(1));
            assert_eq!(a.screen, s, "O vuelve a {s:?}");
        }
    }

    #[test]
    fn la_pausa_del_panel_cambia_rango_o_modo_sin_perder_la_accion() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Regenerate);
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Regenerate));
        // pausa 3: volver al lanzamiento de la MISMA acción. El checkpoint ya lo
        // escribió el motor al abortar; lo que se reabre es la elección de rango.
        assert_eq!(
            a.pausa_salida(PostPasada::CambiarRango),
            Some(Transition::Ir(Screen::Launch(Action::Regenerate))),
        );
        assert_eq!(
            a.ejecutando,
            Some(Action::Regenerate),
            "la pausa no descarta la pasada en curso"
        );
        // pausa 4: cambiar el modo de pasada ⇒ la lista de pasadas
        assert_eq!(
            a.pausa_salida(PostPasada::CambiarModo),
            Some(Transition::Ir(Screen::Group(Group::Pasadas))),
        );
        // pausa 5 / ESC: eso lo decide el cierre de la pasada, no la pausa
        assert_eq!(a.pausa_salida(PostPasada::Abortada), None);
        assert_eq!(a.pausa_salida(PostPasada::Ninguna), None);
    }

    #[test]
    fn ejecucion_esc_checkpoint_p_pausa_y_salir() {
        let mut a = app();
        a.screen = Screen::Run;
        assert_eq!(a.next(Key::Char('p')), Transition::Ir(Screen::Pause));
        a.next(Key::Esc); // volver de la pausa
        // E NO cambia el modo mientras hay pasada en curso
        assert_eq!(a.next(Key::Char('e')), Transition::Nada);
        // Esc: checkpoint garantizado y al menú (no a lanzamiento)
        assert_eq!(a.next(Key::Esc), Transition::TerminarCheckpoint);
        assert_eq!(a.screen, Screen::HomeSimple);
        // q también sale (el renderer checkpointa antes)
        assert_eq!(a.next(Key::Char('q')), Transition::Salir);

        // pausa: continuar, volver, drive map y volver a pausa, salir
        let mut a = app();
        a.screen = Screen::Run;
        a.next(Key::Char('p'));
        assert_eq!(a.next(Key::Num(1)), Transition::Volver);
        assert_eq!(a.screen, Screen::Run);
        a.next(Key::Char('p'));
        assert_eq!(a.next(Key::Esc), Transition::Volver, "Esc continúa");
        assert_eq!(a.screen, Screen::Run);
        a.next(Key::Char('p'));
        assert_eq!(a.next(Key::Num(2)), Transition::Ir(Screen::DriveMap));
        assert_eq!(a.next(Key::Esc), Transition::Volver);
        assert_eq!(a.screen, Screen::Pause, "el drive map de la pausa vuelve a la pausa");
        assert_eq!(a.next(Key::Num(5)), Transition::Salir);
    }

    #[test]
    fn grupos_navegan_a_lanzamientos_y_vistas() {
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::Group(Group::Pasadas)));
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::Launch(Action::Scan)));
        assert_eq!(a.next(Key::Esc), Transition::Volver);
        assert_eq!(a.screen, Screen::Group(Group::Pasadas));
        assert_eq!(a.next(Key::Num(2)), Transition::Ir(Screen::Launch(Action::Repair)));
        a.next(Key::Esc);
        assert_eq!(a.next(Key::Num(6)), Transition::Ir(Screen::Launch(Action::Speedtest)));
        a.next(Key::Esc); // a home
        a.screen = Screen::HomeExpert;
        a.next(Key::Num(2)); // rescate
        assert_eq!(a.next(Key::Num(2)), Transition::Ir(Screen::Launch(Action::Clone)));
        a.screen = Screen::Group(Group::Forense);
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::ViewerFs));
        a.screen = Screen::Group(Group::Forense);
        assert_eq!(a.next(Key::Num(2)), Transition::Ir(Screen::Launch(Action::Recover)));
        a.screen = Screen::Group(Group::Mapas);
        assert_eq!(a.next(Key::Num(6)), Transition::Ir(Screen::ViewerMaps(MapasItem::Surfmap)));
        a.screen = Screen::Group(Group::Medio);
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::ViewerSmart(SmartItem::Smart)));
        a.screen = Screen::Group(Group::Medio);
        assert_eq!(a.next(Key::Num(4)), Transition::Ir(Screen::Launch(Action::Sanitize)));
        // surfmap: pantalla = resultado, Enter = lectura corta (no EJECUCIÓN VIVA)
        a.screen = Screen::ViewerMaps(MapasItem::Surfmap);
        assert_eq!(a.next(Key::Enter), Transition::EjecutarLigero(Action::Surfmap));
        // forense fs: su pantalla ES el resultado; Enter no lanza nada
        a.screen = Screen::ViewerFs;
        assert_eq!(a.next(Key::Enter), Transition::Nada);
    }

    #[test]
    fn la_pantalla_selftest_inicia_y_aborta_desde_la_maquina() {
        // MEDIO · selftest: la letra elige la acción; la pantalla no declara
        // nada más (el registro se relee al reentrar).
        let mut a = AppState::nuevo(vec![], vec![]);
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('c')),
            Transition::EjecutarLigero(Action::Selftest(SelftestKind::Corto))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('l')),
            Transition::EjecutarLigero(Action::Selftest(SelftestKind::Largo))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('v')),
            Transition::EjecutarLigero(Action::Selftest(SelftestKind::Conveyance))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(
            a.next(Key::Char('a')),
            Transition::EjecutarLigero(Action::Selftest(SelftestKind::Abortar))
        );
        a.screen = Screen::ViewerSmart(SmartItem::Selftest);
        assert_eq!(a.next(Key::Esc), Transition::Volver);
        a.screen = Screen::ViewerSmart(SmartItem::Smart);
        assert_eq!(a.next(Key::Char('c')), Transition::Nada, "SMART no tiene acciones");
    }

    #[test]
    fn el_lanzamiento_speedtest_elige_lineal_o_seek_sin_ejecutar() {
        // speedtest: las teclas de modo no ejecutan nada; Enter sí.
        let mut a = AppState::nuevo(vec![], vec![]);
        a.ir(Screen::Launch(Action::Speedtest));
        assert_eq!(a.next(Key::Char('s')), Transition::Nada);
        assert!(a.speed_seek, "'s' elige el modo seek sin lanzar");
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Speedtest));
        let mut b = AppState::nuevo(vec![], vec![]);
        b.ir(Screen::Launch(Action::Speedtest));
        b.next(Key::Char('s'));
        assert_eq!(b.next(Key::Char('l')), Transition::Nada);
        assert!(!b.speed_seek, "'l' devuelve al modo lineal");
        // el conmutador de modo NO existe en ningún otro lanzamiento
        let mut c = AppState::nuevo(vec![], vec![]);
        c.ir(Screen::Launch(Action::Scan));
        assert_eq!(c.next(Key::Char('s')), Transition::Nada);
        assert!(!c.speed_seek);
    }

    #[test]
    fn el_panel_de_recover_conmuta_el_modo_sin_ejecutar() {
        // FORENSE · recover: m/c/a eligen el modo de recuperación (qué tanto
        // llega el carving); ninguna tecla ejecuta nada por sí sola.
        let mut a = AppState::nuevo(vec![], vec![]);
        a.ir(Screen::Launch(Action::Recover));
        assert_eq!(a.recover_mode, RecoverMode::Metadatos, "default metadatos");
        assert_eq!(a.next(Key::Char('c')), Transition::Nada);
        assert_eq!(a.recover_mode, RecoverMode::Carving);
        assert_eq!(a.next(Key::Char('a')), Transition::Nada);
        assert_eq!(a.recover_mode, RecoverMode::Ambos);
        assert_eq!(a.next(Key::Char('m')), Transition::Nada);
        assert_eq!(a.recover_mode, RecoverMode::Metadatos);
        // el selector de modo recover NO existe en ningún otro lanzamiento
        let mut b = AppState::nuevo(vec![], vec![]);
        b.ir(Screen::Launch(Action::Scan));
        assert_eq!(b.next(Key::Char('c')), Transition::Nada);
        assert_eq!(b.next(Key::Char('a')), Transition::Nada);
        assert_eq!(b.next(Key::Char('m')), Transition::Nada);
        assert_eq!(
            b.recover_mode,
            RecoverMode::Metadatos,
            "ninguna tecla ajena toca el modo"
        );
    }

    #[test]
    fn reanudar_oferta_detectada_y_lanzamiento() {
        let mut a = AppState::nuevo(
            vec![ficha_raw("/dev/rdisk9")],
            vec![Pendiente { unit: 9, accion: Action::Repair }],
        );
        a.screen = Screen::HomeSimple;
        assert_eq!(a.next(Key::Num(5)), Transition::Ir(Screen::Reanudar));
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::Launch(Action::Reanudar)));
        assert_eq!(a.reanudar_unit, Some(9), "la pasada a reanudar queda fijada");
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Reanudar));
    }

    #[test]
    fn el_subpanel_de_ajuste_vuelve_al_panel_con_esc() {
        // T29 (RF-5, aclaración 2026-12-03): la pantalla intermedia de un
        // campo es una pantalla de la máquina: Esc vuelve al panel AJUSTE sin
        // cambiar nada; q y O la alcanzan como a todas.
        let mut a = app();
        a.screen = Screen::Ajuste;
        a.ir(Screen::AjusteCampo(3));
        assert_eq!(a.next(Key::Esc), Transition::Volver);
        assert_eq!(a.screen, Screen::Ajuste);
        a.screen = Screen::AjusteCampo(1);
        assert_eq!(a.next(Key::Char('q')), Transition::Salir);
    }

    #[test]
    fn ajuste_valida_bulk_sin_dejar_valores_imposibles() {
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(Key::Num(6)), Transition::Ir(Screen::Ajuste));
        assert_eq!(a.next(Key::Num(1)), Transition::Nada, "editar es labor del ajuste puro, no de la navegación");
        assert!(!a.set_bulk(384), "384 no es un bulk del motor");
        assert_eq!(a.ajuste.bulk, 1024, "un rechazo no cambia nada");
        assert!(a.set_bulk(256));
        assert_eq!(a.next(Key::Esc), Transition::Volver);
        assert_eq!(a.screen, Screen::HomeExpert);
    }

    #[test]
    fn el_ajuste_edita_lo_que_la_cli_acepta_y_rechaza_lo_que_rechazaría() {
        // RF-5: el panel no puede ofrecer ninguna combinación que la CLI
        // rechazaría, ni saltarse ninguno de sus topes.
        let mut a = app();
        a.screen = Screen::HomeExpert;
        a.next(Key::Num(6));

        // prefetch: libre (inofensivo; en secuencial sano no gana, dice el
        // mockup — la decisión final es del motor)
        a.set_prefetch(false);
        assert!(!a.ajuste.prefetch);

        // jobs: la puerta es la DETECCIÓN de sólido (exactamente el error de
        // --jobs en la CLI) y el techo es MAX_JOBS (como jobs_decision)
        assert!(!a.set_jobs(4, false), "jobs sin sólido detectado es justo lo que la CLI rechaza");
        assert_eq!(a.ajuste.jobs, None, "el rechazo no cambia nada");
        assert!(a.set_jobs(9, true));
        assert_eq!(a.ajuste.jobs, Some(crate::engine::MAX_JOBS), "techo del motor, no del capricho");

        // sync: los niveles que acepta --sync; None = auto (decide el modo)
        a.set_sync(Some(crate::engine::SyncLevel::Checkpoint));
        assert_eq!(a.ajuste.sync, Some(crate::engine::SyncLevel::Checkpoint));
        a.set_sync(None);
        assert_eq!(a.ajuste.sync, None);

        // compare: auto/on/off (la comparación tras reescribir)
        a.set_compare(Some(true));
        assert_eq!(a.ajuste.compare, Some(true));
        a.set_compare(None);
        assert_eq!(a.ajuste.compare, None);

        // bloque/reintentos: los topes de la CLI (--block 1..=65536, --retry 1..=255)
        a.set_bloque(256);
        assert_eq!(a.ajuste.bloque, 256);
        a.set_bloque(70000);
        assert_eq!(a.ajuste.bloque, 65536, "la CLI clampa; el panel ofrece lo mismo, jamás más");
        a.set_bloque(0);
        assert_eq!(a.ajuste.bloque, 1);
        a.set_reintentos(300);
        assert_eq!(a.ajuste.reintentos, 255);
        a.set_reintentos(0);
        assert_eq!(a.ajuste.reintentos, 1);

        // ventana: validada contra el mapa — no mayor que él, y start < end
        assert!(!a.set_ventana(Some(10), Some(150), 100), "el fin no puede pasar del mapa");
        assert!(!a.set_ventana(Some(50), Some(50), 100), "rango vacío");
        assert!(!a.set_ventana(Some(60), Some(50), 100), "start >= end es lo que el motor llamaría rango vacío");
        assert_eq!(a.ajuste.ventana, None, "ningún rechazo toca la ventana");
        assert!(a.set_ventana(Some(10), Some(100), 100), "el fin puede llegar justo al borde del mapa");
        assert_eq!(a.ajuste.ventana, Some((10, 100)));
        assert!(a.set_ventana(None, None, 100), "vacío = mapa completo");
        assert_eq!(a.ajuste.ventana, None);
    }

    #[test]
    fn el_ajuste_se_inicializa_desde_lo_que_fijo_la_cli() {
        // «Lo que ves es lo que se aplica»: el panel arranca mostrando los
        // MISMO valores que la CLI fijó para esta sesión (semilla desde la
        // gramática real de parse_common, no un default inventado).
        let o = crate::parse_common(&[
            "img.raw".into(),
            "--id".into(),
            "7".into(),
            "--bulk".into(),
            "256".into(),
            "--no-prefetch".into(),
            "--jobs".into(),
            "2".into(),
            "--compare".into(),
            "on".into(),
            "--sync".into(),
            "checkpoint".into(),
            "--block".into(),
            "512".into(),
            "--retry".into(),
            "2".into(),
            "--start".into(),
            "100".into(),
            "--end".into(),
            "200".into(),
        ]);
        let aj = Ajuste::desde_opts(&o);
        assert_eq!(aj.bulk, 256);
        assert!(!aj.prefetch);
        assert_eq!(aj.jobs, Some(2));
        assert_eq!(aj.compare, Some(true));
        assert_eq!(aj.sync, Some(crate::engine::SyncLevel::Checkpoint));
        assert_eq!(aj.bloque, 512);
        assert_eq!(aj.reintentos, 2);
        assert_eq!(aj.ventana, Some((100, 200)));
        // sin flags, el panel muestra exactamente los defaults del motor
        let d = crate::parse_common(&["img.raw".into(), "--id".into(), "7".into()]);
        let ad = Ajuste::desde_opts(&d);
        assert_eq!(ad.bulk, 1024);
        assert!(ad.prefetch);
        assert_eq!(ad.jobs, None);
        assert_eq!(ad.compare, None);
        assert_eq!(ad.sync, None);
        assert_eq!(ad.bloque, 128);
        assert_eq!(ad.reintentos, 3);
        assert_eq!(ad.ventana, None);
    }

    #[test]
    fn el_cierre_deja_saber_si_quedaba_dano() {
        // T34 (campo A5): ISLOTES necesita poder decir «no hay daño
        // registrado» cuando la pasada cerró limpia, en vez de pedir --map.
        let mut a = app();
        a.screen = Screen::Run;
        a.fin_pasada(false);
        assert_eq!(a.danos_registrados, Some(false), "cierre sin pendientes");
        let mut a = app();
        a.screen = Screen::Run;
        a.fin_pasada(true);
        assert_eq!(a.next(Key::Enter), Transition::Ir(Screen::Islotes));
        assert_eq!(a.danos_registrados, Some(true), "con pendientes sí quedó daño");
        assert_eq!(
            app().danos_registrados,
            None,
            "sin pasada reciente no se puede afirmar nada"
        );
    }

    #[test]
    fn cierre_sin_con_pendientes_y_islotes() {
        // sin pendientes: cierre ⇒ menú
        let mut a = app();
        a.screen = Screen::Run;
        a.fin_pasada(false);
        assert_eq!(a.screen, Screen::Cierre { pendientes: false });
        assert_eq!(a.next(Key::Enter), Transition::Ir(Screen::HomeSimple));
        // con pendientes: cierre ⇒ ISLOTES; marcar; ventana derivada
        let mut a = app();
        a.screen = Screen::Run;
        a.fin_pasada(true);
        assert_eq!(a.next(Key::Enter), Transition::Ir(Screen::Islotes));
        a.islotes = vec![Islote { start: 100, end: 140 }, Islote { start: 900, end: 905 }];
        assert!(a.marcar_islote(1));
        assert!(a.marcar_islote(2));
        assert!(a.marcar_islote(2), "marcar es un toggle idempotente");
        assert!(!a.marcar_islote(7), "fuera de la lista no se marca");
        assert_eq!(a.marcados, vec![0], "el 2 quedó desmarcado al segundo toque");
        assert_eq!(a.next(Key::Char('l')), Transition::Ir(Screen::IslotesVentana));
        // El anuncio de la ventana derivada se confirma en el panel de
        // LANZAMIENTO (ningún atajo salta ese panel): ahí se ven el bisturí y
        // las puertas que la pasada heredó.
        assert_eq!(
            a.next(Key::Enter),
            Transition::Ir(Screen::Launch(Action::Regenerate))
        );
        assert_eq!(
            a.next(Key::Enter),
            Transition::Ejecutar(Action::Regenerate),
            "el lanzamiento confirmado sí ejecuta"
        );
    }

    #[test]
    fn un_numero_grande_de_la_lista_marca_y_la_pagina_salta_a_su_fila() {
        // T43 (campo C 2026-12-04, fase3.map con 941 islotes): en vivo la
        // lectura era UNA tecla, así que el número largo no existía y los
        // islotes 23+ quedaban inalcanzables. El número es un entero.
        let mut a = app();
        a.screen = Screen::Islotes;
        a.islotes = (0..941u64)
            .map(|i| Islote {
                start: i * 10,
                end: i * 10 + 5,
            })
            .collect();
        a.ajustar_islotes(20);
        assert_eq!(a.next(Key::Num(147)), Transition::Nada);
        assert!(a.marcados.contains(&146), "el islote 147 quedó marcado");
        assert_eq!(
            a.islotes_pagina, 7,
            "la página salta para que la fila marcada sea visible"
        );
    }

    #[test]
    fn el_paginador_de_islotes_avanza_honesto_y_se_agota_sin_rodear() {
        let mut a = app();
        a.screen = Screen::Islotes;
        a.islotes = (0..941u64)
            .map(|i| Islote {
                start: i * 10,
                end: i * 10 + 5,
            })
            .collect();
        a.ajustar_islotes(20);
        assert_eq!(a.islotes_paginas(), 48, "ceil(941 / 20)");
        for _ in 0..5 {
            a.next(Key::Char('n'));
        }
        assert_eq!(a.islotes_pagina, 5);
        a.islotes_pagina = 47;
        a.next(Key::Char('n'));
        assert_eq!(a.islotes_pagina, 47, "la última página no se salta ni rodea");
        a.next(Key::Char('p'));
        assert_eq!(a.islotes_pagina, 46);
        for _ in 0..60 {
            a.next(Key::Char('p'));
        }
        assert_eq!(a.islotes_pagina, 0, "el principio es un muro honesto");
    }

    #[test]
    fn un_numero_fuera_de_la_lista_de_islotes_avisa_sin_marcar_nada() {
        // T43 con el aviso que ya existe (T41) y la escala del campo D (972
        // filas): el operador tiene que ver que su número no estaba en la lista,
        // no recibir silencio — y la lista no puede moverse por un número falso.
        let mut a = app();
        a.screen = Screen::Islotes;
        a.islotes = (0..972)
            .map(|i| Islote {
                start: i * 10,
                end: i * 10 + 5,
            })
            .collect();
        a.ajustar_islotes(20);
        a.islotes_pagina = 48; // la última de 49
        assert_eq!(a.next(Key::Num(4000)), Transition::Nada);
        assert_eq!(a.islotes_pagina, 48, "un número inexistente no mueve la página");
        assert!(a.marcados.is_empty(), "fuera de la lista no se marca nada");
        assert!(a.take_aviso_bad(), "la pantalla debe decir qué filas hay");
        assert_eq!(a.next(Key::Char('n')), Transition::Nada);
        assert_eq!(a.islotes_pagina, 48, "la última página se agota: no rodea");
    }

    #[test]
    fn el_cierre_con_pendientes_no_persegue_con_los_islotes() {
        // Cierre con pendientes ⇒ ISLOTES. Desde ISLOTES, Esc tiene que devolver
        // al MENÚ: si el cierre se queda en la pila, Esc reabre el mismo cierre
        // y cierre↔islotes se persiguen sin salida (destapado en el smoke PTY).
        let mut a = app();
        a.modo = Modo::Expert;
        a.screen = Screen::Run;
        a.fin_pasada(true);
        assert_eq!(a.next(Key::Enter), Transition::Ir(Screen::Islotes));
        assert_eq!(a.next(Key::Esc), Transition::Volver, "Esc desde ISLOTES vuelve a casa");
        assert_eq!(a.screen, Screen::HomeExpert);
        assert_eq!(a.next(Key::Num(0)), Transition::Salir, "desde casa sí se puede salir");
    }

    #[test]
    fn tecla_sin_efecto_no_movio_nada() {
        let mut a = app();
        a.screen = Screen::HomeSimple;
        let antes = a.screen;
        assert_eq!(a.next(Key::Num(8)), Transition::Nada);
        assert_eq!(a.next(Key::Num(127)), Transition::Nada);
        assert_eq!(a.next(Key::Char('z')), Transition::Nada);
        assert_eq!(a.next(Key::Enter), Transition::Nada, "Enter sin panel activo no lanza");
        assert_eq!(a.screen, antes);
    }

    #[test]
    fn accion_desde_checkpoint_de_checkpoint() {
        // RunMode del motor → acción de la interfaz (para REANUDAR)
        assert_eq!(Action::from_run_mode(RunMode::Repair), Action::Repair);
        assert_eq!(Action::from_run_mode(RunMode::TestWrite), Action::Testwrite);
    }

    // ---------- T8: paridad click ≡ tecla (RF-3) ----------

    /// El renderer construye este layout al pintar el frame (borde superior
    /// en la fila 0 de la terminal: el cuerpo empieza en la 1).
    fn layout_of(body: &[&str]) -> FrameLayout {
        FrameLayout {
            body: body.iter().map(|s| s.to_string()).collect(),
            body_top: 1,
        }
    }

    fn tap(row: u16) -> MouseTap {
        MouseTap { col: 10, row }
    }

    #[test]
    fn click_en_home_simple_equivale_a_su_tecla() {
        // cuerpo igual al que pinta el bucle: barra de objetivo + casa simple
        let body = [
            "regrow · objetivo x · [o]bjetivo [q]salir",
            "MENÚ SIMPLE",
            " 1. Escanear y reparar",
            " 2. Solo escanear",
            " 3. Regenerar rango (con las advertencias del original)",
            " 4. Estado y estadísticas",
            " 5. Reanudar donde quedó",
            " 9. Modo experto",
            " 0. Salir (checkpoint garantizado)",
        ];
        let l = layout_of(&body);
        // fila de terminal → tecla que la máquina debe recibir
        assert_eq!(from_mouse(&tap(1), &l), None, "la barra de objetivo no es clicable");
        assert_eq!(from_mouse(&tap(2), &l), None, "el título no es clicable");
        for (row, n) in [(3u16, 1usize), (4, 2), (5, 3), (6, 4), (7, 5), (8, 9), (9, 0)] {
            assert_eq!(from_mouse(&tap(row), &l), Some(Key::Num(n)), "fila {row}");
        }
        // y la equivalencia es REAL: el mismo next() produce la misma transición
        let mut a = app();
        a.screen = Screen::HomeSimple;
        let k = from_mouse(&tap(6), &l).unwrap(); // "4. Estado"
        assert_eq!(a.next(k), Transition::Ir(Screen::Estado));
        assert_eq!(from_mouse(&tap(11), &l), None, "click fuera del cuerpo: nada");
    }

    #[test]
    fn click_en_home_experto_y_grupos_equivale_a_su_tecla() {
        let home = [
            "MENÚ EXPERTO",
            " 1. Pasadas (scan · repair · refresh · regenerate · prescan · speedtest)",
            " 2. Rescate / copia",
            " 3. Forense (solo lectura): capa lógica fs · recuperar desde imagen",
            " 4. Mapas y visualización",
            " 5. Medio",
            " 6. Ajuste de la pasada",
            " 7. Islotes pendientes (lista por tamaño; nº marcar · ventana derivada)",
            " 9. Modo simple",
            " 0. Salir (checkpoint garantizado)",
        ];
        let l = layout_of(&home);
        assert_eq!(from_mouse(&tap(2), &l), Some(Key::Num(1)));
        assert_eq!(from_mouse(&tap(6), &l), Some(Key::Num(5)));
        assert_eq!(from_mouse(&tap(7), &l), Some(Key::Num(6)));
        let mut a = app();
        a.screen = Screen::HomeExpert;
        assert_eq!(a.next(from_mouse(&tap(2), &l).unwrap()), Transition::Ir(Screen::Group(Group::Pasadas)));

        let grupo = [
            "GRUPO · PASADAS",
            " 1. Solo escanear",
            " 2. Escanear y reparar",
            " 3. Refrescar sectores lentos",
            " 4. Regenerar rango",
            " 5. Prescan (por ahora desde la CLI)",
            " 6. Speedtest (por ahora desde la CLI)",
            "Esc: volver",
        ];
        let lg = layout_of(&grupo);
        assert_eq!(from_mouse(&tap(2), &lg), Some(Key::Num(1)));
        assert_eq!(from_mouse(&tap(7), &lg), Some(Key::Num(6)));
        assert_eq!(from_mouse(&tap(8), &lg), None, "la fila 'Esc: volver' no es una opción numerada");
        let mut a = app();
        a.screen = Screen::Group(Group::Pasadas);
        assert_eq!(a.next(from_mouse(&tap(3), &lg).unwrap()), Transition::Ir(Screen::Launch(Action::Repair)));
    }

    #[test]
    fn click_en_una_fila_de_islotes_equivale_a_su_numero() {
        // Las filas de ISLOTES llevan la marca ■/□ ANTES del nº: seguir siendo
        // la misma tecla es lo que hace falta para marcar un islote a golpe de
        // click igual que a golpe de nº.
        let body = [
            "objetivo · medio",
            "ISLOTES PENDIENTES · 2 islotes ordenados por tamaño (rango [inicio, fin))",
            "  □ 1. 0..100 · 100 sectores · 0.05 MiB · pendiente",
            "  ■ 2. 400..450 · 50 sectores · 0.02 MiB · pendiente machacada",
            "(el mapa maestro NO se edita: la ventana genera un artefacto derivado)",
        ];
        let l = layout_of(&body);
        assert_eq!(from_mouse(&tap(3), &l), Some(Key::Num(1)), "sin marcar también es clicable");
        assert_eq!(from_mouse(&tap(4), &l), Some(Key::Num(2)), "marcado sigue siendo clicable");
        assert_eq!(from_mouse(&tap(5), &l), None, "la advertencia final no es una opción");
        let mut a = app();
        a.screen = Screen::Islotes;
        a.islotes = vec![Islote { start: 0, end: 100 }, Islote { start: 400, end: 450 }];
        assert_eq!(a.next(from_mouse(&tap(3), &l).unwrap()), Transition::Nada);
        assert_eq!(a.marcados, vec![0], "el click marcó el islote 1");
    }

    #[test]
    fn click_en_objetivo_y_lanzamiento() {
        let body = [
            "SELECCIÓN DE OBJETIVO (desde cualquier pantalla con 'o')",
            "▶ 1. /dev/rdisk9 — 1000 · HDD mecánico · reanudable",
            "  2. fase3.img — 64 · medio desconocido · imagen: aviso (gate G)",
            "(o r + ruta para un objetivo explicito · Esc volver al menú)",
        ];
        let l = layout_of(&body);
        assert_eq!(from_mouse(&tap(2), &l), Some(Key::Num(1)), "el marcado ▶ sigue siendo clicable");
        assert_eq!(from_mouse(&tap(3), &l), Some(Key::Num(2)));
        assert_eq!(from_mouse(&tap(4), &l), None);
        let mut a = app();
        assert_eq!(a.next(from_mouse(&tap(3), &l).unwrap()), Transition::Volver);
        assert_eq!(a.objetivo, 1);

        // Lanzamiento: sin filas numeradas; el click no inventa ejecuciones
        let launch = [
            "Objetivo: x — 64 sectores",
            "  barrido bulk       128/256/512/1024", // texto con números NO es opción
            "  10.5 Gb — no es una fila de opción",
            "Enter: ejecutar · Esc: volver · o: cambiar objetivo",
        ];
        let ll = layout_of(&launch);
        for row in 1..=4 {
            assert_eq!(from_mouse(&tap(row), &ll), None, "lanzamiento sin numeración: {row}");
        }
    }

    #[test]
    fn flujo_completo_sin_raton() {
        // RF-3: ningún flujo requiere ratón — selector→simple→lanzamiento→
        // ejecución→checkpoint→casa, solo teclas.
        let mut a = AppState::nuevo(vec![ficha_raw("/dev/rdisk9")], vec![]);
        assert_eq!(a.next(Key::Num(1)), Transition::Volver); // elegir objetivo
        assert_eq!(a.screen, Screen::HomeSimple);
        assert_eq!(a.next(Key::Num(1)), Transition::Ir(Screen::Launch(Action::Repair)));
        assert_eq!(a.next(Key::Enter), Transition::Ejecutar(Action::Repair));
        // el ejecutor pone la app en Run:
        a.screen = Screen::Run;
        assert_eq!(a.next(Key::Esc), Transition::TerminarCheckpoint);
        assert_eq!(a.screen, Screen::HomeSimple);
        assert_eq!(a.next(Key::Num(0)), Transition::Salir);
    }

    // ---------- T11: puertas † (confirmación escrita) ----------

    #[test]
    fn confirmacion_requerida_tabla_de_puertas() {
        use crate::menucore::model::Confirmacion::{Advertencias, Ninguna, Palabra, Sobrescribir};
        use crate::menucore::model::{confirmacion_requerida as cr, ConfirmCtx};
        let sin = ConfirmCtx::default();
        let con_destino = ConfirmCtx { destino_existe: true };

        assert_eq!(cr(Action::Clone, &sin), Palabra { es: "COPIAR", en: "COPY" });
        assert_eq!(cr(Action::Testwrite, &sin), Palabra { es: "ESCRIBIR", en: "WRITE" });
        assert_eq!(cr(Action::Sanitize, &sin), Palabra { es: "BORRAR", en: "ERASE" });
        // rescue: la pregunta SOLO si la imagen destino ya existe
        assert_eq!(cr(Action::Rescue, &sin), Advertencias, "destino nuevo: advertencias, sin pregunta");
        assert_eq!(cr(Action::Rescue, &con_destino), Sobrescribir);
        // regen-rango: las advertencias del original, sin palabra que teclear
        assert_eq!(cr(Action::Regenerate, &sin), Advertencias);
        // lo no destructivo no tiene puerta
        for a in [
            Action::Scan,
            Action::Repair,
            Action::Refresh,
            Action::Reanudar,
            Action::Recover,
            Action::Prescan,
            Action::Speedtest,
            Action::Surfmap,
        ] {
            assert_eq!(cr(a, &sin), Ninguna, "{a:?} no debe pedir nada");
        }
    }

    #[test]
    fn palabra_erronea_no_ejecuta_la_correcta_si() {
        let mut a = app();
        a.screen = Screen::Launch(Action::Testwrite);
        assert_eq!(
            a.next(Key::Enter),
            Transition::PedirPalabra { accion: Action::Testwrite, es: "ESCRIBIR", en: "WRITE" }
        );
        // discrepancia ⇒ puerta cerrada (no ejecuta, no escribe, no pierde la sesión)
        assert_eq!(a.confirmar("ESCRIBIRX"), Transition::Nada);
        assert_eq!(a.confirmar("escríbo"), Transition::Nada);
        assert_eq!(a.confirmar(""), Transition::Nada);
        assert_eq!(a.ejecutando, None, "una palabra que no coincide jamás ejecuta");
        // la palabra válida en cualquiera de los dos idiomas y en cualquier caso
        assert_eq!(a.confirmar(" Escribir "), Transition::Ejecutar(Action::Testwrite));
        assert_eq!(a.confirmacion, None, "la puerta ya no está pendiente");
        assert_eq!(a.ejecutando, Some(Action::Testwrite));

        // rescue con destino existente: pregunta de sobrescritura, no palabra
        let mut b = app();
        b.destino_rescue_existe = true;
        b.screen = Screen::Launch(Action::Rescue);
        assert_eq!(b.next(Key::Enter), Transition::PedirSobreescritura(Action::Rescue));
        assert_eq!(b.confirmar_sobreescritura(false), Transition::Nada);
        assert_eq!(b.ejecutando, None, "un «no» no sobrescribe nada");
        assert_eq!(b.confirmar_sobreescritura(true), Transition::Ejecutar(Action::Rescue));

        // rescue sin destino: se lanza directo (las advertencias se LEEN, no se teclean)
        let mut c = app();
        c.screen = Screen::Launch(Action::Rescue);
        assert_eq!(c.next(Key::Enter), Transition::Ejecutar(Action::Rescue));
    }

    #[test]
    fn el_resize_no_mueve_la_maquina() {
        // T35 (RF-12): cambiar el tamaño de la terminal no es una tecla del
        // operador. La máquina no hace NADA con él — solo ordena repintar.
        // Desde cualquier pantalla, Resize es `Nada` y jamás cambia la pantalla.
        let mut a = app();
        for (screen, nombre) in [
            (Screen::Objetivo, "OBJETIVO"),
            (Screen::HomeSimple, "HOME simple"),
            (Screen::HomeExpert, "HOME experto"),
            (Screen::Group(Group::Pasadas), "GROUP"),
            (Screen::Launch(Action::Scan), "LAUNCH"),
            (Screen::Ajuste, "AJUSTE"),
            (Screen::AjusteCampo(7), "AJUSTE campo"),
            (Screen::Islotes, "ISLOTES"),
            (Screen::Cierre { pendientes: true }, "CIERRE"),
        ] {
            a.screen = screen;
            assert_eq!(
                a.next(Key::Resize),
                Transition::Nada,
                "Resize debe ser Nada en {nombre}"
            );
            assert_eq!(a.screen, screen, "Resize no debe salir de {nombre}");
        }
    }
}
