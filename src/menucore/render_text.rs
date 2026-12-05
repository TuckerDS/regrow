// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Menú de sesión compartida (sucesor del `menu::run` 0.7.0): el bucle de
//! screens y el pipeline de lanzamientos viven AQUÍ una sola vez; dos
//! renderers los consumen:
//! - `TextRenderer` (texto plano; build de campo o terminal no capaz), y
//! - la vista viva de `ui::live` (pantalla alternativa crossterm), que solo
//!   aporta cómo se leen las teclas y cómo se pinta cada pantalla.
//!
//! Lo que NO cambia (spec 003): llamadas al motor (`process_run` con el
//! mismo `RunMode` y `CommonOpts`), puertas y confirmaciones (palabras
//! tecleadas), gramática log/mapfile/state, reanudación por detección y
//! checkpoint al salir.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::engine::RunMode;
use crate::textos;
use crate::log::{DiskLog, Flag, PanelStats, Record};
use crate::source::{list_native_disks, MediaKind, NativeDisk, SectorSource};
use crate::state::{
    load_pending, list_pending, resume_note, resume_plan, state_path, Checkpoint, ResumePlan,
};
use crate::{process_run, CommonOpts};

use super::app::{
    Action, AppState, Group, Key, PasadaVista, PostPasada, RecoverMode, Screen, SelftestKind,
    Transition, VentanaIslotes,
};
use super::model::{self, Objective};

/// 1 Mb = 1048576 B / 512 B por sector. Los rangos aceptan sufijo M/m para
/// megabytes (equivale a ×2048 sectores).
pub const SECTORS_PER_MB: u64 = 1048576 / 512; // 2048

/// Celdas del mapa visual de una unidad.
const MAP_CELLS: usize = 0x208;

// ---------- interfaz del renderer ----------

/// Cómo el bucle lee: una tecla de menú o una línea de texto libre.
/// El renderer de texto responde con líneas; la vista viva con eventos.
pub trait KeyIO {
    /// Tecla de menú. `prompt` se muestra antes de leer. None = EOF/cierre.
    fn read_key(&mut self, prompt: &str) -> Option<Key>;
    /// Línea de texto libre (rangos, rutas, palabras †). None = EOF.
    fn ask_line(&mut self, prompt: &str) -> Option<String>;
    /// Número EMPEZADO (T43): `primero` es el dígito ya pulsado. El vivo
    /// sigue aceptando dígitos en la fila del prompt —Enter cierra el número,
    /// Esc lo abandona y señala declinación, sin Enter—. El plano lo devuelve
    /// tal cual: su lectura ya es la línea entera.
    fn read_number_from(&mut self, _prompt: &str, primero: usize) -> Option<usize> {
        Some(primero)
    }
    /// La última tecla vino de un click (paridad click≡tecla, RF-3): el click
    /// ya es un número completo y no abre la fila de número (T43).
    fn tras_clic(&self) -> bool {
        false
    }
}

/// Cómo el bucle pinta una pantalla completa (título + filas).
pub trait View {
    fn show_screen(&mut self, title: &str, lines: &[String]);
    /// El renderer vivo (alt-screen) elige el objetivo en su propia pantalla
    /// OBJETIVO (RF-1, T28); el de texto conserva el selector plano cocido.
    fn viva(&self) -> bool {
        false
    }
    /// Filas que quedan para los datos de una lista tras las líneas que la
    /// acompañan (T43). El vivo la mide en caliente y cuenta el envoltorio
    /// real de cada acompañante (una barra de objetivo con ruta larga son
    /// tres filas, no una); None = sin límite conocido, que es el plano: allí
    /// las listas salen enteras y no se promete paginación.
    fn filas_para(&self, _otras: &[&str]) -> Option<usize> {
        None
    }
    /// Nota breve que el operador debe ver DESPUÉS de la sección en curso
    /// (T41): el renderer de texto la imprime tal cual; el vivo la retiene y
    /// la pinta DENTRO del siguiente frame — su repintada con `Clear(All)`
    /// borraría cualquier impresión suelta, que es el silencio que el campo
    /// C 2026-12-04 convirtió en defecto.
    fn nota(&mut self, text: &str) {
        println_safe!("{}", text);
    }
    /// Secciones cuya salida es del motor o un listado largo: el renderer de
    /// texto las imprime tal cual; el vivo baja de la pantalla alternativa
    /// para que salgan en pantalla normal (barra `\r` y Ctrl+C intactos).
    /// El cierre recibe el MISMO renderer para poder lanzar dentro una pasada
    /// con panel (`run_pass`).
    fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View));
    /// Pasada larga. El renderer de texto la corre tal cual (el camino de
    /// siempre); la interfaz viva la corre en un hilo propio mientras pinta el
    /// panel de ejecución. `rango` es el tramo real que recorre el motor.
    fn run_pass(
        &mut self,
        job: Box<dyn FnOnce() -> ExitCode + Send>,
        objetivo: &str,
        rango: (u32, u32),
    ) -> PasadaVista {
        let _ = (objetivo, rango);
        // Camino de siempre: la pasada corre aquí y su texto ya se imprimió.
        PasadaVista {
            code: job(),
            notas: Vec::new(),
            resumen: Vec::new(),
            post: PostPasada::Ninguna,
        }
    }
    /// Cierre de pasada. El vivo pinta su panel con el resumen y devuelve la
    /// tecla con que el usuario lo cerró (la máquina decide qué significa).
    /// El renderer de texto no añade pantalla: su resumen ya se imprimió y su
    /// flujo de teclas es el de siempre. El título viene del catálogo (como
    /// el de cualquier pantalla): el vivo jamás cocina idioma.
    fn show_cierre(&mut self, title: &str, lines: &[String]) -> Option<Key> {
        let _ = (title, lines);
        None
    }
}

/// Convierte una línea leída en la tecla de la máquina: número → Num,
/// una letra → Char, línea vacía → Enter, «esc» → Esc.
pub fn key_from_line(line: &str) -> Key {
    let s = line.trim();
    if s.is_empty() {
        return Key::Enter;
    }
    if s.eq_ignore_ascii_case("esc") || s == "\u{1b}" {
        return Key::Esc;
    }
    if let Ok(n) = s.parse::<usize>() {
        return Key::Num(n);
    }
    if let Some(c) = s.chars().next() {
        return Key::Char(c.to_ascii_lowercase());
    }
    Key::Char('?')
}

/// Renderer de texto plano: stdin/stdout de toda la vida, barra de estado
/// `\r` o líneas (la que emite el motor, inalterada).
pub struct TextIO {
    reader: Box<dyn BufRead>,
}

impl TextIO {
    pub fn from_stdin() -> Self {
        TextIO { reader: Box::new(io::stdin().lock()) }
    }
    #[cfg(test)]
    pub fn from_cursor(data: std::io::Cursor<&'static [u8]>) -> Self {
        TextIO { reader: Box::new(data) }
    }
}

/// Hueco garantizado entre el texto fijo de un prompt y la respuesta del
/// operador (campo A4 2026-12-04: «empty or Esc: back without changing0
/// 2621440» salía pegado y era ilegible). Nunca doble hueco.
pub fn prompt_gap(prompt: &str) -> String {
    if prompt.ends_with(' ') {
        prompt.to_string()
    } else {
        format!("{prompt} ")
    }
}

impl KeyIO for TextIO {
    fn read_key(&mut self, prompt: &str) -> Option<Key> {
        self.ask_line(prompt).map(|l| key_from_line(&l))
    }
    fn ask_line(&mut self, prompt: &str) -> Option<String> {
        print_safe!("{}", prompt_gap(prompt));
        let _ = io::stdout().flush();
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                while line.ends_with('\n') || line.ends_with('\r') {
                    line.pop();
                }
                Some(line)
            }
        }
    }
}

pub struct TextRenderer;

impl View for TextRenderer {
    fn show_screen(&mut self, title: &str, lines: &[String]) {
        println_safe!();
        for l in lines {
            println_safe!("{l}");
        }
        let _ = title; // el texto plano ya trae su título en la primera fila
    }
    // El texto plano ya está plano: la sección se imprime tal cual y el cierre
    // recibe el mismo renderer para lanzar su pasada sin panel.
    fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
        let this = self as &mut dyn View;
        f(this);
    }
}

/// ¿El texto tecleado significa «retroceder»?: la palabra `esc` o la tecla
/// ESC física, que en un prompt de línea llega como byte `\x1b` suelto
/// (T39: los prompts planos prometen ESC; si el byte se toma por valor se
/// fabrican rutas y números fantasma).
pub fn es_retroceso(s: &str) -> bool {
    let s = s.trim();
    s.eq_ignore_ascii_case("esc") || s == "\u{1b}"
}

fn ask(io: &mut dyn KeyIO, prompt: &str) -> Option<String> {
    io.ask_line(prompt)
}

/// (campo A2 2026-12-03) Salidas breves de visores: quedan a la vista en la
/// pantalla normal hasta que el operador pulse Enter. Si la interfaz viva
/// sube demasiado pronto, tapa la salida y parece que no pasó nada.
/// Llamar SIEMPRE dentro de una sección `with_plain`.
fn pause_view(io: &mut dyn KeyIO) {
    println_safe!();
    println_safe!("{}", textos::t("rt_viewer_pause"));
    let _ = io.ask_line("");
}

fn ask_sector(io: &mut dyn KeyIO, prompt: &str, default: u64, total: u64) -> Option<u64> {
    match ask(io, prompt) {
        None => None,
        Some(l) if l.trim().is_empty() => Some(default),
        Some(l) if es_retroceso(&l) => None,
        Some(l) => match parse_sector(&l, total) {
            Some(v) => Some(v),
            None => {
                println_safe!("{}", textos::tf("rt_bad_value", &[&(l)]));
                None
            }
        },
    }
}

/// Sector dado como número o Mb con sufijo M/m (×2048); saturado al total.
pub fn parse_sector(s: &str, total: u64) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(mb) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        let mb: u64 = mb.trim().parse().ok()?;
        return Some(mb.saturating_mul(SECTORS_PER_MB).min(total));
    }
    let v: u64 = s.parse().ok()?;
    Some(v.min(total))
}

// ---------- objetivo activo ----------

/// Contexto del objetivo abierto: lo que el menú 0.7.0 guardaba en sus
/// variables de bucle, ahora explícito.
pub struct Ctx {
    pub target: Objective,
    pub total: u32,
    pub media: MediaKind,
    pub dev_path: Option<PathBuf>,
    pub pending: Option<Checkpoint>,
}

/// Abre el objetivo (lectura), deriva la unidad de registros como el menú de
/// siempre y carga el checkpoint pendiente. Imprime la ficha y los avisos.
pub fn open_ctx(o: &mut CommonOpts, target: &Objective) -> Result<Ctx, ExitCode> {
    if !o.id_explicit {
        if let Objective::Raw(p) = &target {
            if let Some(n) = model::raw_unit_number(p) {
                o.id = n;
            }
        }
    }
    // `o` espeja SIEMPRE el objetivo activo: los visores ligero (smart,
    // selftest, speedtest, maps, fs) viajan por el mismo camino que la CLI,
    // y la CLI lee el objetivo de las opciones. Sin este espejo, un objetivo
    // elegido en el menú resultaba invisible para ellos (campo A2 2026-12-03:
    // «the image or --raw/--dev is missing»).
    match target {
        Objective::Raw(p) => {
            o.image = None;
            o.raw = model::raw_unit_number(p);
            o.dev = Some(p.clone());
        }
        Objective::Image(p) => {
            o.image = Some(p.clone());
            o.raw = None;
            o.dev = None;
        }
    }
    let (display, src) = match target.open(false) {
        Ok(v) => v,
        Err(e) => {
            eprintln_safe!("{}", textos::tf("rt_open_err", &[&(e)]));
            return Err(ExitCode::from(1));
        }
    };
    let media = src.media();
    println_safe!("{}", textos::tf("rt_unit_opened", &[&(display), &(src.sector_count()), &(media.label())]));
    if matches!(target, Objective::Raw(_)) {
        println_safe!("{}", textos::t("rt_warn_raw"));
    } else {
        println_safe!("{}", textos::t("rt_warn_image"));
    }
    let total = src.sector_count().min(u32::MAX as u64) as u32;
    if total == 0 {
        eprintln_safe!("{}", textos::t("rt_zero_sectors"));
        return Err(ExitCode::from(1));
    }
    let dev_path = target.raw_path();
    let pending = match load_pending(&o.log_dir, o.id) {
        Ok(cp) => cp,
        Err(e) => {
            eprintln_safe!("{}", textos::tf("rt_state_read_warn", &[&(state_path(&o.log_dir, o.id).display()), &(e)]));
            None
        }
    };
    if let Some(cp) = &pending {
        if resume_plan(cp, cp.mode, total as u64).is_some() {
            println_safe!("{}", textos::tf("rt_has_pass", &[&(resume_note(cp))]));
        } else {
            println_safe!("{}", textos::tf("rt_cp_no_pending", &[&(resume_note(cp))]));
        }
    }
    Ok(Ctx {
        target: target.clone(),
        total,
        media,
        dev_path,
        pending,
    })
}

/// El menú delega en `process_run` exactamente como el CLI: trabaja por
/// rangos continuos y nunca aporta plan quirúrgico. (Espeja la firma del
/// motor, de ahí el permiso de argumentos.)
#[allow(clippy::too_many_arguments)]
fn process_run_menu(
    src: &mut dyn SectorSource,
    display: &str,
    dev_path: Option<&Path>,
    o: &CommonOpts,
    start: u32,
    end: u32,
    mode: RunMode,
    prev: Option<&Checkpoint>,
    plan: Option<crate::SurgicalPlan>,
) -> ExitCode {
    process_run(src, display, dev_path, o, start, end, mode, prev, plan)
}

pub fn print_native_disks() -> Vec<NativeDisk> {
    let disks = list_native_disks();
    if disks.is_empty() {
        println_safe!("{}", textos::t("rt_no_native"));
        println_safe!("{}", textos::t("rt_unit_hint"));
        return disks;
    }
    println_safe!("{}", textos::t("rt_native_list"));
    for (i, d) in disks.iter().enumerate() {
        println_safe!(
            "  [{}] {:>14}  {:>12}  {}",
            i + 1,
            d.label,
            format_size(d.sectors),
            d.media.label()
        );
    }
    // Salir del selector desnudo es una tecla, no un error (campo A1).
    println_safe!("{}", textos::t("rt_unit_hint"));
    disks
}

/// Tamaño humano a partir de sectores (para el listado de unidades).
pub fn format_size(sectors: u64) -> String {
    let mb = sectors >> 11;
    if mb < 0x2800 {
        format!("{mb} Mb")
    } else {
        format!("{} Gb", mb >> 10)
    }
}

// ---------- acciones y panel de lanzamiento ----------

pub fn action_label(a: Action) -> String {
    match a {
        Action::Repair => textos::t("rt_act_repair"),
        Action::Scan => textos::t("rt_act_scan"),
        Action::Refresh => textos::t("rt_act_refresh"),
        Action::Regenerate => textos::t("rt_act_regen"),
        Action::Prescan => textos::t("rt_act_prescan"),
        Action::Speedtest => textos::t("rt_act_speedtest"),
        Action::Rescue => textos::t("rt_act_rescue"),
        Action::Clone => textos::t("rt_act_clone"),
        Action::Recover => textos::t("rt_act_recover"),
        Action::Testwrite => textos::t("rt_act_battery"),
        Action::Sanitize => textos::t("rt_act_sanitize"),
        Action::Surfmap => textos::t("rt_act_surfmap"),
        Action::Reanudar => textos::t("rt_act_resume"),
        Action::Selftest(_) => textos::t("rt_act_selftest"),
    }
}

/// Acción → modo del motor (Reanudar toma el modo del checkpoint). Idéntico
/// al despacho de verbos del CLI.
pub fn mode_of_action(a: Action, cp: Option<&Checkpoint>) -> Option<RunMode> {
    match a {
        Action::Repair => Some(RunMode::Repair),
        Action::Scan => Some(RunMode::Scan),
        Action::Refresh => Some(RunMode::Refresh),
        Action::Regenerate => Some(RunMode::Regenerate),
        Action::Testwrite => Some(RunMode::TestWrite),
        Action::Reanudar => Some(cp?.mode),
        _ => None,
    }
}

/// Panel de lanzamiento: objetivo, ajuste que REALMENTE se aplica (con los
/// motivos de cada puerta) y cómo ejecutar. Las advertencias fuertes de cada
/// modo se muestran aquí, igual que en el menú 0.7.0.
/// Ficha del objetivo activo, para las decisiones puras del modelo.
fn ficha(ctx: &Ctx) -> model::MediaInfo {
    model::MediaInfo {
        objective: ctx.target.clone(),
        path: ctx.target.path().clone(),
        label: ctx
            .target
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| ctx.target.path().display().to_string()),
        sectors: Some(ctx.total as u64),
        media: ctx.media,
        resumable: ctx.pending.is_some(),
    }
}

/// El panel se siembra con lo que fijó la CLI (`Ajuste::desde_opts`) y el
/// operador lo edita: estos valores son exactamente los que se materializan
/// en las opciones del pipeline (así `effective_options` y el motor ven lo
/// mismo que ve el panel — «lo que ves es lo que se aplica»).
/// Con ventana derivada (`ventana`), la pasada se convierte en quirúrgica:
/// recibe el ARTIFACTO como mapfile ajeno (`--import-map`) y su resultado se
/// anota en `<artefacto>.regrow.map`, jamás en el maestro (`map_path = None`).
fn opts_efectivos(
    o: &CommonOpts,
    a: &super::app::Ajuste,
    ventana: Option<&VentanaIslotes>,
) -> CommonOpts {
    let mut v = o.clone();
    v.bulk = Some(a.bulk);
    v.no_prefetch = !a.prefetch;
    v.jobs = a.jobs;
    v.compare = a.compare;
    v.sync = a.sync;
    v.block = a.bloque;
    v.retries = a.reintentos as u8;
    if let Some((s, e)) = a.ventana {
        v.start = s as u32;
        v.end = Some(e as u32);
    }
    if let Some(w) = ventana {
        v.start = w.start;
        v.end = Some(w.end);
        v.import_map = Some(w.artefacto.clone());
        v.map_path = None;
    }
    v
}

/// Fila del panel: marca de puerta apagada + clave alineada + valor + motivo.
/// El motivo NUNCA se recorta aquí: el frame lo envuelve (jamás trunca un
/// motivo de puerta).
fn ajuste_row(r: &model::OptRow) -> String {
    let mut key: String = textos::t(r.clave).chars().collect();
    while key.chars().count() < 18 {
        key.push(' ');
    }
    if r.disponible {
        format!("  {} {} · {}", key, r.valor, r.motivo)
    } else {
        format!("✗ {} {} · {}", key, r.valor, r.motivo)
    }
}

pub fn launch_lines(
    state: &AppState,
    ctx: &Ctx,
    o: &CommonOpts,
    a: Action,
    ventana: Option<&VentanaIslotes>,
) -> Vec<String> {
    let mut v = Vec::new();
    v.push(textos::tf("rt_objective_line", &[&(ctx.target.path().display()), &(ctx.total), &(ctx.media.label())]));
    // Pasada quirúrgica: la del bisturí sobre los islotes marcados, o la que
    // la CLI pidió con --import-map. Se anuncia ANTES del ajuste, porque es lo
    // que cambia el tamaño y el recorrido de la pasada.
    let surgical = ventana.is_some() || o.import_map.is_some();
    if let Some(w) = ventana {
        v.push(String::new());
        v.push(textos::tf("rt_bisturi_derived", &[&(nombre_archivo(&w.artefacto))]));
        v.push(textos::tf("rt_window_line", &[&(w.start), &(w.end), &(w.sectores), &(tramos_pendentes_menu(w.tramos))]));
    } else if let Some(imp) = &o.import_map {
        v.push(String::new());
        v.push(textos::tf("rt_bisturi_ajeno", &[&(imp.display())]));
    }
    v.push(String::new());
    v.push(textos::t("rt_ajuste_header"));
    // Una sola fuente: las filas son las decisiones del motor (RF-4/RF-5).
    if let Some(mode) = mode_of_action(a, ctx.pending.as_ref()) {
        let opts = opts_efectivos(o, &state.ajuste, ventana);
        for r in model::effective_options(a, &ficha(ctx), &opts, mode, surgical) {
            v.push(ajuste_row(&r));
        }
    }
    match a {
        Action::Refresh => {
            v.push(String::new());
            v.push(textos::t("rt_refresh_1"));
            v.push(textos::t("rt_refresh_2"));
            v.push(textos::t("rt_refresh_3"));
        }
        Action::Regenerate => {
            v.push(String::new());
            v.push(textos::t("rt_regen_1"));
            v.push(textos::t("rt_regen_2"));
            v.push(textos::t("rt_regen_3"));
        }
        Action::Testwrite => {
            v.push(String::new());
            v.push(textos::t("rt_battery_1"));
            v.push(textos::t("rt_battery_2"));
            v.push(textos::t("rt_battery_3"));
            v.push(textos::t("rt_battery_4"));
            v.push(textos::t("rt_battery_5"));
        }
        Action::Speedtest => {
            v.push(String::new());
            v.push(textos::t("rt_speed_1"));
            v.push(textos::tf(
                "rt_speed_keys",
                &[&{ if state.speed_seek { textos::t("rt_speed_seek") } else { textos::t("rt_speed_lineal") } }],
            ));
            v.push(textos::t("rt_speed_nov"));
        }
        Action::Recover => {
            v.push(String::new());
            v.push(textos::tf(
                "rt_rec_keys",
                &[&{ match state.recover_mode {
                    RecoverMode::Metadatos => textos::t("rt_rec_metadatos"),
                    RecoverMode::Carving => textos::t("rt_rec_carving"),
                    RecoverMode::Ambos => textos::t("rt_rec_both"),
                } }],
            ));
            v.push(textos::t("rt_rec_manifest"));
            v.push(textos::t("rt_rec_never"));
        }
        Action::Reanudar => {
            if let Some(cp) = &ctx.pending {
                v.push(String::new());
                v.push(textos::tf("rt_resuming", &[&(resume_note(cp))]));
            }
        }
        _ => {}
    }
    // La puerta se anuncia con su propia decisión: palabra † o pregunta de
    // sobrescritura (regen-rango y rescue nuevo solo tienen advertencias).
    match model::confirmacion_requerida(
        a,
        &model::ConfirmCtx {
            destino_existe: state.destino_rescue_existe,
        },
    ) {
        model::Confirmacion::Palabra { es, en } => {
            v.push(textos::tf("rt_dagger_confirm", &[&(es), &(en)]));
        }
        model::Confirmacion::Sobrescribir => {
            v.push(textos::t("rt_img_exists"));
        }
        _ => {}
    }
    v.push(textos::t("rt_launch_keys"));
    v
}

// ---------- ejecución de la pasada ----------

/// Pipeline idéntico al bucle 0.7.0: oferta de reanudación → rango → apertura
/// en modo escritura → pasada (`run_pass`) → relectura del checkpoint.
/// El ajuste del panel (`ajuste`, sembrado desde la CLI) se materializa aquí:
/// lo declarado en él ES lo que recibe el motor, no solo lo que muestra el
/// panel de lanzamiento. `None` = se declinó o bloqueó ANTES de correr el motor
/// (el menú vuelve atrás, como el `continue` de 0.7.0).
/// Rango del lanzamiento: la ventana derivada manda sobre el rango (coordenadas
/// absolutas, lo que la máquina anunció en ISLOTES); el checkpoint reanudable
/// es donde el bisturí vuelve, nunca antes; el rango fijado por AJUSTE se reusa
/// tal cual… salvo tras el «cambiar rango» de la pausa (T33): entonces se
/// pregunta DIRECTAMENTE, con el cursor como default de la respuesta vacía —
/// aceptar es preservar, cambiar es teclear.
fn rango_de_lanzamiento(
    io: &mut dyn KeyIO,
    ventana: Option<&VentanaIslotes>,
    resume_from: Option<&super::super::state::ResumePlan>,
    opciones: &CommonOpts,
    total64: u64,
    reprogramar: bool,
) -> Option<(u64, u64)> {
    match (ventana, resume_from) {
        (Some(w), Some(p)) => Some((
            (w.start as u64).max(p.start as u64),
            (w.end as u64).min(p.end as u64),
        )),
        (Some(w), None) => Some((w.start as u64, w.end as u64)),
        (None, Some(p)) => {
            if reprogramar {
                let start = ask_sector(
                    io,
                    &textos::tf("rt_replan_first_q", &[&(p.start)]),
                    p.start as u64,
                    total64,
                )?;
                let end = ask_sector(
                    io,
                    &textos::tf("rt_replan_last_q", &[&(p.end)]),
                    p.end as u64,
                    total64,
                )?;
                Some((start, end))
            } else {
                Some((p.start as u64, p.end as u64))
            }
        }
        (None, None) => {
            let fijo = opciones.start != 0 || opciones.end.is_some();
            if fijo && !reprogramar {
                let e = opciones
                    .end
                    .map(|e| (e as u64).min(total64))
                    .unwrap_or(total64);
                Some((opciones.start as u64, e))
            } else {
                let d_first = opciones.start as u64;
                let d_last = opciones.end.map(|e| (e as u64).min(total64)).unwrap_or(total64);
                let start = if reprogramar {
                    ask_sector(io, &textos::tf("rt_replan_first_q", &[&d_first]), d_first, total64)?
                } else {
                    ask_sector(io, &textos::t("rt_first_q"), 0, total64)?
                };
                let end = if reprogramar {
                    ask_sector(io, &textos::tf("rt_replan_last_q", &[&d_last]), d_last, total64)?
                } else {
                    ask_sector(io, &textos::t("rt_last_q"), total64, total64)?
                };
                Some((start, end))
            }
        }
    }
}

/// Lo que el operador trae del menú al lanzamiento de una pasada: la acción
/// elegida, el ajuste del panel, la ventana derivada en trámite y la promesa
/// de reprogramar rango (T33). Viaja junta porque viaja junta: las cuatro
/// nacen en la pantalla.
struct IntencionLanzamiento<'a> {
    action: Action,
    ajuste: &'a super::app::Ajuste,
    ventana: Option<&'a VentanaIslotes>,
    reprogramar: bool,
}

fn run_pipeline(
    io: &mut dyn KeyIO,
    view: &mut dyn View,
    o: &mut CommonOpts,
    ctx: &mut Ctx,
    intencion: &IntencionLanzamiento,
) -> Option<PasadaVista> {
    let action = intencion.action;
    let ajuste = intencion.ajuste;
    let ventana = intencion.ventana;
    let reprogramar = intencion.reprogramar;
    // Reanudar: el checkpoint manda (unidad y modo).
    let cp = if action == Action::Reanudar {
        let unit = o.id;
        match load_pending(&o.log_dir, unit) {
            Ok(Some(cp)) => Some(cp),
            _ => {
                println_safe!("{}", textos::t("rt_no_checkpoint"));
                return None;
            }
        }
    } else {
        None
    };
    let mode = match mode_of_action(action, cp.as_ref()) {
        Some(m) => m,
        None => {
            println_safe!("{}", textos::t("rt_cli_only"));
            return None;
        }
    };
    // Puertas y advertencias del modo (paridad 0.7.0).
    if mode == RunMode::Regenerate {
        if ctx.media == MediaKind::Ssd && !o.ssd_wear_ok {
            println_safe!("{}", textos::t("rt_ssd_blocked"));
            println_safe!("{}", textos::t("rt_ssd_relaunch"));
            return None;
        }
        if ctx.media == MediaKind::Ssd {
            println_safe!("{}", textos::t("rt_ssd_warnok"));
        } else if ctx.media == MediaKind::Unknown {
            println_safe!("{}", textos::t("rt_ssd_unknown"));
        }
        match ask(io, &textos::t("rt_continue_q")) {
            Some(l) if l.trim().eq_ignore_ascii_case("y") => {}
            // «esc» del prompt vivo (o la palabra escrita a propósito) es
            // declinación INTENCIONADA: no merece aviso.
            Some(l) if es_retroceso(&l) => return None,
            // Tropiezos (vacío, «yy» por autorepeat, «n», cualquier texto):
            // la paridad CLI dice NO, y el operador tiene derecho a saber por
            // qué volvió al menú (campo C 2026-12-04: el silencio era el bug).
            Some(_) => {
                view.nota(&textos::t("rt_gate_declined"));
                return None;
            }
            None => return None, // EOF/terminal caída: sin teatro
        }
    }
    // Oferta de reanudación solo si el checkpoint corresponde a este modo.
    let mut resume_from: Option<ResumePlan> = None;
    let mut prev: Option<Checkpoint> = None;
    // Ventana derivada: la pasada es quirúrgica, así que SOLO puede reanudar el
    // plan de tramos que quedó guardado (barrer su rango de forma continua está
    // prohibido por la red de seguridad del motor). Si el checkpoint pendiente
    // es de otra cosa, esta ventana es una pasada nueva y lo dice.
    let mut reanudar_tramos = false;
    let mut ventana_agotada = false;
    let cp_oferta: Option<Checkpoint> = match action {
        Action::Reanudar => cp.clone(),
        _ => ctx.pending.clone(),
    };
    if let Some(cp) = cp_oferta {
        if let Some(w) = ventana {
            let rp = crate::state::ranges_path(&o.log_dir, o.id);
            let plan_guardado = crate::state::RangePlan::load(&rp).ok();
            let coincide = plan_guardado
                .as_ref()
                .map(|s| {
                    s.unit == o.id
                        && s.mode == mode
                        && cp.mode == mode
                        && s.window_start == w.start
                        && s.window_end == w.end
                })
                .unwrap_or(false);
            if coincide {
                println_safe!("{}", textos::tf("rt_resuming_window", &[&(resume_note(&cp))]));
                println_safe!("{}", textos::tf("rt_ranges_in", &[&(rp.display())]));
                prev = Some(cp.clone());
                reanudar_tramos = true;
                match resume_plan(&cp, mode, w.end as u64) {
                    // El checkpoint fija DÓNDE vuelve el bisturí: los tramos se
                    // recortan desde su último sector completado.
                    Some(p) => resume_from = Some(p),
                    None => {
                        println_safe!("{}", textos::tf("rt_window_done", &[&(crate::state::state_path(&o.log_dir, o.id).display())]));
                        ventana_agotada = true;
                    }
                }
            } else {
                println_safe!("{}", textos::tf("rt_new_overwrites", &[&(resume_note(&cp)), &(crate::state::state_path(&o.log_dir, o.id).display())]));
            }
        } else if let Some(plan) = resume_plan(&cp, mode, ctx.total as u64) {
            println_safe!("{}", textos::tf("rt_pass_label", &[&(resume_note(&cp))]));
            let reanudar = if action == Action::Reanudar {
                true // el usuario ya eligió reanudar
            } else {
                match ask(io, &textos::t("rt_resume_q")) {
                    Some(l) => l.trim().is_empty() || l.trim().eq_ignore_ascii_case("y"),
                    None => false,
                }
            };
            if reanudar {
                resume_from = Some(plan);
                prev = Some(cp.clone());
            } else {
                println_safe!("{}", textos::t("rt_fresh_start"));
            }
        }
    }
    // Rango: el del checkpoint si se reanuda; si no, el fijado por el panel de
    // ajuste o por `--start/--end`, o preguntado (número o Mb con 'M').
    // Aquí es donde el ajuste declarado en el panel se convierte en las
    // opciones que ve el motor (opts_efectivos): lo que el panel muestra ES lo
    // que la pasada aplica, con los mismos topes con que fue editado.
    if ventana_agotada {
        // El checkpoint dice que la ventana ya está recorrida: no hay nada que
        // relanzar (y barrirla otra vez sería tocar lo ya reparado).
        return None;
    }
    let opciones = opts_efectivos(o, ajuste, ventana);
    let total64 = ctx.total as u64;
    let (start, end) = rango_de_lanzamiento(
        io,
        ventana,
        resume_from.as_ref(),
        &opciones,
        total64,
        reprogramar,
    )?;
    if start >= end {
        println_safe!("{}", textos::tf("rt_range_empty", &[&(start), &(end), &(ctx.total)]));
        return None;
    }
    let write_mode = mode != RunMode::Scan;
    let (display, src) = match ctx.target.open(write_mode) {
        Ok(v) => v,
        Err(e) => {
            eprintln_safe!("{}", textos::tf("rt_open_err", &[&(e)]));
            return None;
        }
    };
    // Reanudar implica preservar el histórico de la cadena de logs (misma
    // regla que el CLI con --resume). El clone por pasada evita que el
    // merge se propague a las pasadas siguientes del menú.
    let mut oo = if prev.is_some() {
        CommonOpts {
            merge: true,
            resume: reanudar_tramos,
            ..opciones.clone()
        }
    } else {
        opciones
    };
    // Ventana derivada: el artefacto se escribe AQUÍ (el anuncio no escribe
    // nada) y la pasada se arma como quirúrgica, con el mismo verbo y las
    // mismas puertas que `--import-map` por CLI. El maestro solo se leyó.
    let plan = match ventana {
        Some(w) => {
            let maestro = match crate::mapfile::MapFile::load(&w.maestro) {
                Ok(m) => m,
                Err(e) => {
                    eprintln_safe!("{}", textos::tf("rt_master_read_err", &[&(w.maestro.display()), &(e)]));
                    return None;
                }
            };
            if let Err(e) = escribir_artefacto_ventana(&maestro, w) {
                eprintln_safe!("{}", textos::tf("rt_derived_write_err", &[&(w.artefacto.display()), &(e)]));
                return None;
            }
            println_safe!("{}", textos::tf("rt_derived_written", &[&(w.artefacto.display())]));
            match crate::build_surgical_plan(&oo, mode, src.sector_count(), (start as u32, end as u32)) {
                Ok(p) => p,
                Err(_) => return None,
            }
        }
        None => None,
    };
    let plan = match plan {
        Some(p) if p.ranges.is_empty() => {
            println_safe!("{}", textos::t("rt_nothing_pending"));
            crate::state::Checkpoint::remove(&crate::state::state_path(&o.log_dir, o.id));
            crate::state::RangePlan::remove(&crate::state::ranges_path(&o.log_dir, o.id));
            return None;
        }
        other => other,
    };
    // La ventana efectiva de la pasada es la del plan: del primer al último
    // tramo (la barra y los contadores zooman sobre la zona dañada).
    let (run_start, run_end) = match &plan {
        Some(p) => (p.window.0, p.window.1),
        None => (start as u32, end.min(u32::MAX as u64) as u32),
    };
    oo.start = run_start;
    oo.end = Some(run_end);
    // La pasada corre en el renderer: texto plano = aquí mismo; interfaz viva =
    // hilo del motor + panel de ejecución (con su checkpoint garantizado por el
    // hook `progress` del motor, igual que en CLI).
    let dev_path = ctx.dev_path.clone();
    let etiqueta = display.clone();
    let vista = view.run_pass(
        Box::new(move || {
            let mut src = src;
            process_run_menu(
                &mut *src,
                &display,
                dev_path.as_deref(),
                &oo,
                run_start,
                run_end,
                mode,
                prev.as_ref(),
                plan,
            )
        }),
        &etiqueta,
        (run_start, run_end),
    );
    if vista.code != ExitCode::SUCCESS {
        println_safe!("{}", textos::t("rt_pass_ended_err"));
    }
    // El checkpoint cambia con cada pasada (se borra al completar y se
    // actualiza al abortar): se relee para la próxima oferta.
    ctx.pending = load_pending(&o.log_dir, o.id).ok().flatten();
    Some(vista)
}

/// Lo que la última pasada dejó dicho, para que su cierre pueda mostrarse.
#[derive(Debug)]
pub struct ResumenCierre {
    /// Filas del resumen, tomadas de los contadores con que el motor cerró.
    pub lineas: Vec<String>,
    /// La pasada no llegó al final (lo abortó el operador o falló sola).
    pub abortada: bool,
}

/// Filas del panel de cierre (mockup CIERRE): el veredicto, el resumen desde el
/// reporte de la pasada y lo que queda pendiente. Sin pasada previa no inventa
/// números: dice solo lo que sabe.
pub fn cierre_lines(ultima: Option<&ResumenCierre>, pendientes: bool) -> Vec<String> {
    let mut v = Vec::new();
    match ultima {
        Some(r) => {
            v.push(if r.abortada {
                textos::t("rt_title_interrupted")
            } else {
                textos::t("rt_title_complete")
            });
            v.push(String::new());
            v.extend(r.lineas.iter().cloned());
            v.push(String::new());
        }
        None => v.push(
            textos::t("rt_pass_closed"),
        ),
    }
    v.push(if pendientes {
        textos::t("rt_work_pending")
    } else {
        textos::t("rt_all_done")
    });
    v
}

// ---------- forense de solo lectura (visor fs vivo) -------------------------

/// Forense · fs: visor interactivo de la capa lógica. Cada vuelta pinta el
/// directorio actual con las filas de `regrow fs ls` numeradas; nº selecciona,
/// d entra, u sube, v vuelca hex (tope 4 sectores por entrada) y Esc sale.
/// Toda la navegación es local: la máquina solo ve el Esc final ( ViewerFs →
/// Volver ). El medio jamás se escribe: la manija es la misma apertura
/// de solo lectura del CLI.
pub fn run_fs_viewer(io: &mut dyn KeyIO, o: &CommonOpts) {
    let mut args: Vec<String> = Vec::new();
    if let Some(p) = &o.image {
        args.push(p.display().to_string());
    }
    if let Some(n) = o.raw {
        args.extend_from_slice(&["--raw".into(), n.to_string()]);
    }
    if let Some(p) = &o.dev {
        args.extend_from_slice(&["--dev".into(), p.display().to_string()]);
    }
    if let Some(m) = &o.map_path {
        args.extend_from_slice(&["--map".into(), m.display().to_string()]);
    }
    let mut vis = match crate::fsops::FsViewer::open(&args) {
        Ok(v) => v,
        Err((msg, _)) => {
            println_safe!("{msg}");
            println_safe!("{}", textos::t("rt_fs_part_hint"));
            return;
        }
    };
    println_safe!("{}", textos::tf("rt_fs_readonly", &[&(vis.label)]));
    let mut cur = vis.root;
    let mut pila: Vec<usize> = Vec::new();
    let mut sel: Option<usize> = None;
    loop {
        for l in vis.listing(cur) {
            println_safe!("{l}");
        }
        if let Some(s) = sel {
            println_safe!("{}", textos::tf("rt_fs_selected", &[&(vis.walk.entries[s].name)]));
        }
        println_safe!("{}", textos::t("rt_fs_keys"));
        let key = match io.read_key(&textos::t("rt_key_q")) {
            Some(k) => k,
            None => return,
        };
        match key {
            Key::Esc => return,
            Key::Num(0) => sel = None,
            Key::Num(n) => {
                let kids = vis.kids(cur);
                match kids.get(n - 1) {
                    Some(&k) => sel = Some(k),
                    None => println_safe!("{}", textos::tf("rt_fs_no_entry", &[&(n)])),
                }
            }
            Key::Char('d') => match sel {
                Some(s) if vis.walk.entries[s].is_directory => {
                    pila.push(cur);
                    cur = s;
                    sel = None;
                }
                Some(s) => println_safe!("{}", textos::tf("rt_fs_not_dir", &[&(vis.walk.entries[s].name)])),
                None => println_safe!("{}", textos::t("rt_fs_pick_first")),
            },
            Key::Char('u') => match pila.pop() {
                Some(p) => {
                    cur = p;
                    sel = None;
                }
                None => println_safe!("{}", textos::t("rt_fs_at_root")),
            },
            Key::Char('v') => {
                let target = sel.unwrap_or(cur);
                let nombre = vis.walk.entries[target].name.clone();
                let sectores = vis.walk.entries[target].sectors;
                let bytes = vis.read_entry(target, 4);
                println_safe!("{}", textos::tf("rt_fs_hex_title", &[&(nombre), &(bytes.len() / 512), &(sectores)]));
                for l in crate::fsops::hex_dump_lines(&bytes) {
                    println_safe!("{l}");
                }
            }
            _ => {}
        }
    }
}

// ---------- MEDIO: smart / selftest / speedtest (los tres de solo lectura) --

/// Target del runner: como lo abriría la CLI (crudo, dev o imagen).
fn target_args(o: &CommonOpts, head: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = head.iter().map(|s| s.to_string()).collect();
    if let Some(n) = o.raw {
        args.extend_from_slice(&["--raw".into(), n.to_string()]);
    } else if let Some(p) = &o.dev {
        args.extend_from_slice(&["--dev".into(), p.display().to_string()]);
    } else if let Some(p) = &o.image {
        args.push(p.display().to_string());
    }
    if o.id_explicit {
        args.extend_from_slice(&["--id".into(), o.id.to_string()]);
    }
    args
}

/// MEDIO · smart: la pantalla ES el resultado, con la MISMA salida (y el
/// mismo código) que `regrow smart`: SMART si hay dispositivo, forense ATA
/// cuando el paso directo existe, y la palabra honesta cuando no.
pub fn run_smart_view(o: &CommonOpts) -> ExitCode {
    crate::cli_smart(&target_args(o, &[]))
}

/// MEDIO · selftest: `None` imprime el registro; una variante inicia o
/// aborta el mandato smartctl correspondiente. Sobre imagen, la CLI dice la
/// verdad (rc 2) y nada se inicia.
pub fn run_selftest_view(o: &CommonOpts, kind: Option<SelftestKind>) -> ExitCode {
    let head: &[&str] = match kind {
        None => &["status"],
        Some(SelftestKind::Corto) => &["short"],
        Some(SelftestKind::Largo) => &["long"],
        Some(SelftestKind::Conveyance) => &["conveyance"],
        Some(SelftestKind::Abortar) => &["abort"],
    };
    crate::cli_selftest(&target_args(o, head))
}

/// PASADAS · speedtest: línea o seek, por el MISMO camino que la CLI
/// (`cli_speedtest` con sus `build_opts` dentro). No escribe datos: sin log
/// y sin checkpoint.
pub fn run_speedtest_view(o: &mut CommonOpts, seek: bool) -> ExitCode {
    o.seek = seek;
    crate::cli_speedtest(o)
}

fn run_recover_view(io: &mut dyn KeyIO, o: &CommonOpts, modo: RecoverMode) {
    let Some(p) = &o.image else {
        println_safe!("{}", textos::t("rt_rec_need_image"));
        return;
    };
    let Some(m) = &o.map_path else {
        println_safe!("{}", textos::t("rt_rec_need_map"));
        return;
    };
    let Some(out) = ask(io, &textos::t("rt_rec_out_q")) else {
        return;
    };
    let out = out.trim();
    if out.is_empty() {
        return;
    }
    // El modo del panel se traduce al MISMO --carve de la CLI; el manifiesto
    // DFXML (MANIFIESTO.jsonl + MANIFIESTO.xml) lo escribe cli_recover por
    // defecto, como siempre.
    let carve = match modo {
        RecoverMode::Metadatos => "off",
        RecoverMode::Carving => "full",
        RecoverMode::Ambos => "auto",
    };
    let _ = crate::recover::cli_recover(&[
        p.display().to_string(),
        "--map".into(),
        m.display().to_string(),
        "--out".into(),
        out.to_string(),
        "--carve".into(),
        carve.into(),
    ]);
}

// ---------- MAPAS: viewers de resultado corto sobre el mapfile -------------

/// Validación de la resolución de surfmap en el menú: vacío = la de siempre,
/// y solo se acepta 16..=8192; lo demás es None (el llamador anuncia la nota
/// honesta y sigue con el default). El tope coincide con el del CLI.
pub fn surfmap_cells(line: &str) -> Option<usize> {
    let s = line.trim();
    if s.is_empty() {
        return Some(crate::surfmap::SURFMAP_DEFAULT_CELLS);
    }
    let n: u32 = s.parse().ok()?;
    if (16..=8192).contains(&n) {
        Some(n as usize)
    } else {
        None
    }
}

/// Los cinco viewers vivos de MAPAS (más la declinación honesta de annotate)
/// reutilizan los verbos y la gramática de `regrow maps`: stats, diff, export,
/// import y surfmap. El menú solo pregunta rutas; jamás reimplementa formatos.
pub fn run_maps_view(io: &mut dyn KeyIO, o: &CommonOpts, item: super::app::MapasItem) -> ExitCode {
    let Some(map) = &o.map_path else {
        println_safe!("{}", textos::t("rt_maps_need_map"));
        return ExitCode::from(2);
    };
    let map_s = map.to_string_lossy().into_owned();
    match item {
        super::app::MapasItem::Stats => crate::mapops::cli_maps(&["status".into(), map_s]),
        super::app::MapasItem::Diff => match ask(io, &textos::t("rt_diff_map_q")) {
            Some(p) if !p.trim().is_empty() && !es_retroceso(&p) => {
                crate::mapops::cli_maps(&["diff".into(), map_s, p.trim().to_string()])
            }
            _ => {
                println_safe!("{}", textos::t("rt_diff_need_map"));
                ExitCode::from(2)
            }
        },
        super::app::MapasItem::Export => match ask(
            io,
            &textos::t("rt_export_out_q"),
        ) {
            Some(p) if !p.trim().is_empty() && !es_retroceso(&p) => {
                crate::mapops::cli_maps(&["export".into(), map_s, p.trim().to_string()])
            }
            _ => {
                println_safe!("{}", textos::t("rt_export_need_file"));
                ExitCode::from(2)
            }
        },
        super::app::MapasItem::Import => match ask(io, &textos::t("rt_import_text_q")) {
            Some(t) if !t.trim().is_empty() && !es_retroceso(&t) => {
                let texto = t.trim().to_string();
                let destino = match ask(io, &textos::t("rt_import_bin_q")) {
                    Some(d) if !d.trim().is_empty() && !es_retroceso(&d) => d.trim().to_string(),
                    _ => {
                        let mut s = texto.clone();
                        s.push_str(".map");
                        s
                    }
                };
                crate::mapops::cli_maps(&["import".into(), texto, "--out".into(), destino])
            }
            _ => {
                println_safe!("{}", textos::t("rt_import_need_text"));
                ExitCode::from(2)
            }
        },
        super::app::MapasItem::Annotate => {
            println_safe!("{}", textos::t("rt_annotate_cli"));
            ExitCode::from(2)
        }
        super::app::MapasItem::Surfmap => {
            // Lanzamiento ligero: el dominio lo fija el propio mapa binario;
            // la resolución se valida aquí. Se dibuja con el MISMO productor
            // del CLI (`surfmap::render_mapfile`) y el mismo default de salida
            // (<mapa>.surfmap.html); la ruta escrita se muestra al operador.
            let m = match crate::mapfile::MapFile::load(map) {
                Ok(m) => m,
                Err(e) => {
                    println_safe!("{}", textos::tf("rt_map_read_err", &[&(e)]));
                    return ExitCode::from(1);
                }
            };
            let cells = match ask(io, &textos::t("rt_surf_res_q")) {
                Some(l) => match surfmap_cells(&l) {
                    Some(c) => c,
                    None => {
                        println_safe!("{}", textos::t("rt_surf_res_bad"));
                        crate::surfmap::SURFMAP_DEFAULT_CELLS
                    }
                },
                None => crate::surfmap::SURFMAP_DEFAULT_CELLS,
            };
            let out = match ask(io, &textos::t("rt_surf_out_q")) {
                Some(p) if !p.trim().is_empty() && !es_retroceso(&p) => PathBuf::from(p.trim()),
                _ => {
                    let mut s = map_s;
                    s.push_str(".surfmap.html");
                    PathBuf::from(s)
                }
            };
            let html = match crate::surfmap::render_mapfile(&m, cells, 0, m.sector_count) {
                Ok(h) => h,
                Err(e) => {
                    println_safe!("{e}");
                    return ExitCode::from(1);
                }
            };
            match std::fs::write(&out, html.as_bytes()) {
                Ok(()) => {
                    println_safe!("{}", textos::tf("rt_surf_written", &[&(out.display())]));
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    println_safe!("{}", textos::tf("write_err", &[&(out.display()), &(e)]));
                    ExitCode::from(1)
                }
            }
        }
    }
}

// ---------- panel de estadísticas por unidad ----------

/// Una entrada del mapa de unidades: archivo DISK*.LOG (o legacy HDD*.LOG)
/// del directorio de registros.
struct MapEntry {
    unit: u32,
    path: PathBuf,
    log: DiskLog,
}

fn drive_map(dir: &Path) -> io::Result<Vec<MapEntry>> {
    let mut out = Vec::new();
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            // Solo los .LOG activos (los rotados .001-.005 quedan fuera);
            // se aceptan también los nombres legacy para importar históricos.
            let num = name
                .strip_prefix("DISK")
                .or_else(|| name.strip_prefix("HDD"))
                .and_then(|r| r.strip_suffix(".LOG"));
            if let Some(num) = num {
                if let Ok(n) = num.parse::<u32>() {
                    let bytes = fs::read(&path)?;
                    if let Ok(log) = DiskLog::parse(&bytes) {
                        out.push(MapEntry {
                            unit: n,
                            path,
                            log,
                        });
                    }
                }
            }
        }
    }
    out.sort_by_key(|e| e.unit);
    Ok(out)
}

/// Mapa visual del estado de una unidad: 520 celdas '░'; los glifos B/R y las
/// bandas de lentitud T/U/V/D (legacy A/N→B, C/D→R, P→X) se pintan por
/// corrida; R y B mandan sobre las bandas, y entre bandas manda la peor
/// . El span S…L pinta '█' solo donde la celda aún está '░'.
/// span = (fin−inicio)/520.
pub fn render_map(span_start: u64, span_end: u64, records: &[Record]) -> Vec<char> {
    let mut cells = vec!['\u{2591}'; MAP_CELLS];
    let span = span_end.saturating_sub(span_start);
    if span == 0 {
        return cells;
    }
    let cell_span = span.div_ceil(MAP_CELLS as u64);
    let idx = |sec: u64| (((sec - span_start) / cell_span).min(MAP_CELLS as u64 - 1)) as usize;
    // Severidad de las marcas de lentitud  : ░ < T < U < V < D;
    // B/R/Escanado mandan sobre todas ellas.
    let rank = |c: char| -> u8 {
        match c {
            '\u{2591}' => 0,
            'T' => 1,
            'U' => 2,
            'V' => 3,
            'D' => 4,
            _ => 9,
        }
    };
    for r in records {
        let (lo, hi) = (idx(r.sector as u64), idx(r.end() as u64));
        match r.flag.canonical() {
            Flag::R => {
                for cell in &mut cells[lo..=hi] {
                    *cell = 'R';
                }
            }
            Flag::B => {
                for cell in &mut cells[lo..=hi] {
                    if *cell != 'R' {
                        *cell = 'B';
                    }
                }
            }
            f @ (Flag::X | Flag::T | Flag::U | Flag::V) => {
                let (glyph, rk) = match f {
                    Flag::T => ('T', 1u8),
                    Flag::U => ('U', 2),
                    Flag::V => ('V', 3),
                    _ => ('D', 4), // X: la peor banda T4 (glifo clásico 'D')
                };
                for cell in &mut cells[lo..=hi] {
                    if rank(*cell) < rk {
                        *cell = glyph;
                    }
                }
            }
            _ => {}
        }
    }
    for cell in &mut cells[idx(span_start)..=idx(span_end - 1)] {
        if *cell == '\u{2591}' {
            *cell = '\u{2588}'; // '█' escaneado, solo si aún '░'
        }
    }
    cells
}

pub fn statistics(io: &mut dyn KeyIO, o: &CommonOpts) {
    let entries = match drive_map(&o.log_dir) {
        Ok(v) => v,
        Err(e) => {
            eprintln_safe!("{}", textos::tf("maps_cant_read", &[&(o.log_dir.display()), &(e)]));
            return;
        }
    };
    if entries.is_empty() {
        println_safe!("{}", textos::tf("st_empty", &[&(o.log_dir.display())]));
        return;
    }
    for e in &entries {
        println_safe!();
        println_safe!("{}", textos::tf("st_unit_title", &[&(e.unit)]));
        // El log registro solo anomalías + bordes S/L. Con L la pasada está
        // cerrada y el span es exacto; sin L (pasada interrumpida) solo se
        // conoce el arranque y las anomalías registradas hasta la pausa.
        if let Some((s, en, closed)) = crate::log::scan_extent(&e.log) {
            if closed {
                println_safe!("{}", textos::tf("st_scanned", &[&(en - s), &(s), &(en)]));
            } else {
                println_safe!("{}", textos::tf("st_interrupted", &[&(s), &(en - 1)]));
            }
            println_safe!("{}", textos::t("st_legend"));
            for chunk in render_map(s, en, &e.log.records).chunks(104) {
                println_safe!("|{}|", chunk.iter().collect::<String>());
            }
        }
        let ps = PanelStats::from_records(&e.log.records);
        println_safe!("{}", textos::tf("st_bad_persistent", &[&(ps.remain_bad)]));
        println_safe!("{}", textos::tf("st_recovered", &[&(ps.ever_recovered)]));
        let lento = ps.delays + ps.slow1 + ps.slow2 + ps.slow3;
        if lento > 0 {
            println_safe!("{}", textos::tf("st_slow", &[&(lento), &(ps.slow1), &(ps.slow2), &(ps.slow3), &(ps.delays)]));
        }
        if let Some(when) = crate::log::log_created(&e.log.raw_footer) {
            println_safe!("{}", textos::tf("st_last_pass", &[&(when)]));
        }
    }
    // los checkpoints pendientes también se ven aquí, para que
    // el usuario sepa en qué unidad hay una pasada interrumpida que reanudar.
    let pend = list_pending(&o.log_dir);
    if !pend.is_empty() {
        println_safe!();
        println_safe!("{}", textos::t("st_interrupted_head"));
        for (unit, cp) in &pend {
            println_safe!("{}", textos::tf("st_unit_cp", &[&(unit), &(resume_note(cp))]));
        }
    }
    loop {
        println_safe!();
        println_safe!("{}", textos::t("st_opt1"));
        println_safe!("{}", textos::t("st_opt2"));
        println_safe!("{}", textos::t("st_opt3"));
        println_safe!("{}", textos::t("st_opt4"));
        println_safe!("{}", textos::t("st_opt5"));
        println_safe!("{}", textos::t("st_opt6"));
        let choice = match ask(io, &textos::t("st_prompt")) {
            Some(c) => c,
            None => return,
        };
        match choice.trim() {
            "1" => list_flag(&entries, &[Flag::S, Flag::L]),
            "2" => list_flag(&entries, &[Flag::B]),
            "3" => list_flag(&entries, &[Flag::R]),
            "4" => list_flag(&entries, &[Flag::T, Flag::U, Flag::V, Flag::X]),
            "5" => {
                let ok = match ask(
                    io,
                    &textos::t("st_delete_q"),
                ) {
                    Some(l) => l.trim().eq_ignore_ascii_case("y"),
                    None => return,
                };
                if ok {
                    for e in &entries {
                        if let Err(err) = fs::remove_file(&e.path) {
                            eprintln_safe!("{}", textos::tf("st_del_err", &[&(e.path.display()), &(err)]));
                        }
                    }
                    // Un checkpoint sin su log parcial no tiene sentido: la
                    // reanudación perdería los flags ya registrados.
                    for (unit, _) in list_pending(&o.log_dir) {
                        Checkpoint::remove(&state_path(&o.log_dir, unit));
                    }
                    println_safe!("{}", textos::t("st_deleted"));
                    return;
                }
            }
            "6" => return,
            _ => println_safe!("{}", textos::t("st_bad_choice")),
        }
    }
}

fn list_flag(entries: &[MapEntry], flags: &[Flag]) {
    for e in entries {
        let mut n = 0usize;
        for r in &e.log.records {
            if flags.contains(&r.flag) {
                println_safe!("{}", textos::tf("st_unit_row", &[&(e.unit), &(r.render_line())]));
                n += 1;
            }
        }
        if n == 0 {
            let letters: String = flags.iter().map(|f| f.char()).collect();
            println_safe!("{}", textos::tf("st_unit_none", &[&(e.unit), &(letters)]));
        }
    }
}

// ---------- filas de pantalla ----------

pub fn objective_bar(ctx: &Ctx) -> String {
    textos::tf("rt_bar", &[&(ctx.target.path().display()), &(ctx.media.label())])
}

pub fn home_simple_lines() -> Vec<String> {
    vec![
        textos::t("menu_simple"),
        textos::t("menu_s1"),
        textos::t("menu_s2"),
        textos::t("menu_s3"),
        textos::t("menu_s4"),
        textos::t("menu_s5"),
        textos::t("menu_s9"),
        textos::t("menu_0quit"),
    ]
}

pub fn home_expert_lines() -> Vec<String> {
    vec![
        textos::t("menu_expert"),
        textos::t("menu_e1"),
        textos::t("menu_e2"),
        textos::t("menu_e3"),
        textos::t("menu_e4"),
        textos::t("menu_e5"),
        textos::t("menu_e6"),
        textos::t("menu_e7"),
        textos::t("menu_e9"),
        textos::t("menu_0quit"),
    ]
}

pub fn group_lines(g: Group) -> Vec<String> {
    match g {
        Group::Pasadas => vec![
            textos::t("grp_pasadas"),
            textos::t("grp_p1"),
            textos::t("grp_p2"),
            textos::t("grp_p3"),
            textos::t("grp_p4"),
            textos::t("grp_p5"),
            textos::t("grp_p6"),
            textos::t("esc_back"),
        ],
        Group::Rescate => vec![
            textos::t("grp_rescate"),
            textos::t("grp_r1"),
            textos::t("grp_r2"),
            textos::t("esc_back"),
        ],
        Group::Forense => vec![
            textos::t("grp_forense"),
            textos::t("grp_f1"),
            textos::t("grp_f2"),
            textos::t("esc_back"),
        ],
        Group::Mapas => vec![
            textos::t("grp_mapas"),
            textos::t("grp_m1"),
            textos::t("grp_m2"),
            textos::t("grp_m3"),
            textos::t("grp_m4"),
            textos::t("grp_m5"),
            textos::t("grp_m6"),
            textos::t("esc_back"),
        ],
        Group::Medio => vec![
            textos::t("grp_medio"),
            textos::t("grp_d1"),
            textos::t("grp_d2"),
            textos::t("grp_d3"),
            textos::t("grp_d4"),
            textos::t("esc_back"),
        ],
    }
}

pub fn objetivo_lines(state: &AppState) -> Vec<String> {
    let mut v = vec![textos::t("obj_title")];
    for (i, m) in state.objetivos.iter().enumerate() {
        let sel = if i == state.objetivo { "▶ " } else { "  " };
        let gate = if m.gate_image() { textos::t("obj_gate") } else { String::new() };
        let resume = if m.resumable { textos::t("obj_resumable") } else { String::new() };
        v.push(format!(
            "{sel}{}. {} — {} · {}{}{}",
            i + 1,
            m.path.display(),
            m.sectors.map(|s| s.to_string()).unwrap_or_else(|| "?".into()),
            m.media.label(),
            gate,
            resume
        ));
    }
    v.push(textos::t("obj_r_hint"));
    v
}

pub fn reanudar_lines(state: &AppState) -> Vec<String> {
    let mut v = vec![textos::t("resume_title")];
    if state.pendientes.is_empty() {
        v.push(textos::t("resume_none"));
    }
    for (i, p) in state.pendientes.iter().enumerate() {
        v.push(textos::tf("resume_row", &[&(i + 1), &(p.unit), &(action_label(p.accion))]));
    }
    v.push(textos::t("resume_keys"));
    v
}

pub fn ajuste_lines(state: &AppState, solido: bool) -> Vec<String> {
    let a = &state.ajuste;
    let durabilidad = match a.sync {
        None => textos::t("adj_sync_auto"),
        Some(crate::engine::SyncLevel::Off) => textos::t("adj_sync_off"),
        Some(crate::engine::SyncLevel::Checkpoint) => textos::t("adj_sync_cp"),
        Some(crate::engine::SyncLevel::Every) => textos::t("adj_sync_every"),
        Some(crate::engine::SyncLevel::Sector) => textos::t("adj_sync_sector"),
    };
    let jobs = a.jobs.map(|j| j.to_string()).unwrap_or_else(|| "OFF".into());
    let jobs_puerta = if solido {
        textos::tf("adj_jobs_on", &[&(crate::engine::MAX_JOBS)])
    } else {
        textos::t("adj_jobs_off")
    };
    vec![
        textos::t("adj_title"),
        textos::tf("adj_row1", &[&(a.bulk)]),
        textos::tf("adj_row2", &[&(if a.prefetch { "ON" } else { "OFF" })]),
        textos::tf("adj_row3", &[&(jobs), &(jobs_puerta)]),
        textos::tf("adj_row4", &[&(durabilidad)]),
        textos::tf(
            "adj_row5",
            &[&match a.compare {
                Some(true) => "ON",
                Some(false) => "OFF",
                None => "AUTO",
            }],
        ),
        textos::tf("adj_row6", &[&(a.bloque), &(a.reintentos)]),
        textos::tf(
            "adj_row7",
            &[&match a.ventana {
                Some((s, e)) => format!("{s}..{e}"),
                None => "—".to_string(),
            }],
        ),
        textos::t("adj_keys"),
        textos::t("adj_parity"),
        textos::t("adj_esc"),
    ]
}

/// Campo del panel AJUSTE a partir del número o del nombre tal cual se
/// muestra (T29): `1`/`bulk`, `7`/`window`/`ventana`… None = no es campo.
pub fn ajuste_campo_numero(campo: &str) -> Option<u8> {
    match campo.trim().to_ascii_lowercase().as_str() {
        "1" | "bulk" => Some(1),
        "2" | "prefetch" => Some(2),
        "3" | "jobs" => Some(3),
        "4" | "durability" | "durabilidad" => Some(4),
        "5" | "verify" | "verification" => Some(5),
        "6" | "block" | "retries" => Some(6),
        "7" | "window" | "ventana" => Some(7),
        _ => None,
    }
}

/// Valores cerrados que el subpanel puede ofrecer (T29): exactamente los que
/// la CLI aceptaría (RF-4). Vacío = campo de valor libre (entrada inline) o
/// puerta cerrada (jobs sin sólido: la puerta es la respuesta).
pub fn ajuste_opciones(campo: u8, solido: bool) -> Vec<String> {
    match campo {
        1 => ["128", "256", "512", "1024"].iter().map(|s| s.to_string()).collect(),
        2 => vec!["on".to_string(), "off".to_string()],
        3 if solido => (1..=crate::engine::MAX_JOBS).map(|n| n.to_string()).collect(),
        4 => ["auto", "off", "checkpoint", "every", "sector"].iter().map(|s| s.to_string()).collect(),
        5 => vec!["auto".to_string(), "on".to_string(), "off".to_string()],
        _ => Vec::new(), // 3 sin sólido (puerta), 6 y 7 (valor libre)
    }
}

fn ajuste_actual(state: &AppState, campo: u8) -> String {
    let a = &state.ajuste;
    match campo {
        1 => a.bulk.to_string(),
        2 => (if a.prefetch { "ON" } else { "OFF" }).to_string(),
        3 => a.jobs.map(|j| j.to_string()).unwrap_or_else(|| "OFF".into()),
        4 => match a.sync {
            None => "AUTO".to_string(),
            Some(crate::engine::SyncLevel::Off) => "OFF".into(),
            Some(crate::engine::SyncLevel::Checkpoint) => "CHECKPOINT".into(),
            Some(crate::engine::SyncLevel::Every) => "EVERY".into(),
            Some(crate::engine::SyncLevel::Sector) => "SECTOR".into(),
        },
        5 => match a.compare {
            Some(true) => "ON".to_string(),
            Some(false) => "OFF".into(),
            None => "AUTO".into(),
        },
        6 => format!("{} {}", a.bloque, a.reintentos),
        7 => match a.ventana {
            Some((s, e)) => format!("{s}..{e}"),
            None => textos::t("adj_full"),
        },
        _ => String::new(),
    }
}

/// Filas del subpanel AJUSTE·CAMPO (T29): opciones numeradas con el actual
/// resaltado (click≡tecla sobre la fila), puerta con motivo si está cerrada,
/// o la gramática inline del CLI para los campos de valor libre.
pub fn ajuste_campo_lines(state: &AppState, campo: u8, solido: bool, _dominio: u64) -> Vec<String> {
    let nombre = textos::t(match campo {
        1 => "adj_n1",
        2 => "adj_n2",
        3 => "adj_n3",
        4 => "adj_n4",
        5 => "adj_n5",
        6 => "adj_n6",
        _ => "adj_n7",
    });
    let mut v = vec![
        textos::tf("scr_ajuste_campo", &[&(nombre)]),
        textos::tf("adj_campo_cur", &[&(ajuste_actual(state, campo))]),
    ];
    let opts = ajuste_opciones(campo, solido);
    if opts.is_empty() {
        if campo == 3 {
            // puerta: mismo motivo que la fila del panel; nada que ofrecer
            v.push(textos::t("adj_jobs_off"));
        } else if campo == 6 {
            v.push(textos::t("adj_free6"));
        } else {
            v.push(textos::t("adj_free7"));
        }
        // T38: sin opciones la lectura es un ask libre que YA estrena la
        // pregunta; ponerla también en el frame la pintaba dos veces.
        return v;
    }
    let actual = ajuste_actual(state, campo);
    for (i, op) in opts.iter().enumerate() {
        if op.eq_ignore_ascii_case(&actual) {
            v.push(format!("  {}. ▶{}◀", i + 1, op));
        } else {
            v.push(format!("  {}. {}", i + 1, op));
        }
    }
    v.push(textos::t("adj_campo_q"));
    v
}

/// Edición del panel de ajuste: una fila «campo valor…» del operador, con las
/// MISMAS validaciones y topes que aplicaría la CLI (reject igual, clamp
/// igual). Err = el motivo honesto que ve el operador; el estado no cambia.
pub fn ajuste_edit(
    state: &mut AppState,
    campo: &str,
    args: &[&str],
    solido: bool,
    dominio: u64,
) -> Result<(), String> {
    // Acepta el número del panel o su nombre tal cual se muestra (campo A3:
    // la intuición del operador es escribir `bulk 256`, no `1 256`). Misma
    // validación y mismos rechazos con motivo. Un campo sin valor ya no es un
    // error: el renderer lo deriva al subpanel de opciones (T29).
    let campo = match ajuste_campo_numero(campo) {
        Some(1) => "1",
        Some(2) => "2",
        Some(3) => "3",
        Some(4) => "4",
        Some(5) => "5",
        Some(6) => "6",
        Some(_) => "7",
        None => return Err(textos::tf("adj_err_field", &[&(campo.trim())])),
    };
    match campo {
        "1" => {
            let Some(v) = args.first() else {
                return Err(textos::t("adj_err_bulk_value"));
            };
            match v.parse::<usize>() {
                Ok(n) if state.set_bulk(n) => Ok(()),
                Ok(n) => Err(textos::tf("adj_err_bulk_bad", &[&(n)])),
                Err(_) => Err(textos::t("adj_err_number")),
            }
        }
        "2" => match args.first().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on") => {
                state.set_prefetch(true);
                Ok(())
            }
            Some("off") => {
                state.set_prefetch(false);
                Ok(())
            }
            _ => Err(textos::t("adj_err_prefetch")),
        },
        "3" => {
            let Some(v) = args.first() else {
                return Err(textos::t("adj_err_jobs_value"));
            };
            match v.parse::<usize>() {
                Ok(n) if state.set_jobs(n, solido) => Ok(()),
                Ok(n) => Err(textos::tf("adj_err_jobs_off", &[&(n)])),
                Err(_) => Err(textos::t("adj_err_number")),
            }
        }
        "4" => {
            let raw = args.first().map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
            match raw.as_str() {
                "auto" => {
                    state.set_sync(None);
                    Ok(())
                }
                "off" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Off));
                    Ok(())
                }
                "checkpoint" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Checkpoint));
                    Ok(())
                }
                "every" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Every));
                    Ok(())
                }
                "sector" => {
                    state.set_sync(Some(crate::engine::SyncLevel::Sector));
                    Ok(())
                }
                _ => Err(textos::t("adj_err_dur")),
            }
        }
        "5" => match args.first().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on") => {
                state.set_compare(Some(true));
                Ok(())
            }
            Some("off") => {
                state.set_compare(Some(false));
                Ok(())
            }
            Some("auto") => {
                state.set_compare(None);
                Ok(())
            }
            _ => Err(textos::t("adj_err_verify")),
        },
        "6" => {
            let (Some(b), Some(r)) = (args.first(), args.get(1)) else {
                return Err(textos::t("adj_err_block"));
            };
            match (b.parse::<usize>(), r.parse::<u32>()) {
                (Ok(b), Ok(r)) => {
                    state.set_bloque(b);
                    state.set_reintentos(r);
                    Ok(())
                }
                _ => Err(textos::t("adj_err_block_nums")),
            }
        }
        "7" => match (args.first(), args.get(1)) {
            (None, None) => {
                state.set_ventana(None, None, dominio);
                Ok(())
            }
            (Some(s), Some(e)) => match (s.parse::<u64>(), e.parse::<u64>()) {
                (Ok(s), Ok(e)) if state.set_ventana(Some(s), Some(e), dominio) => Ok(()),
                (Ok(s), Ok(e)) => Err(textos::tf("adj_err_window", &[&(s), &(e), &(dominio)])),
                _ => Err(textos::t("adj_err_range")),
            },
            _ => Err(textos::t("adj_err_window_pair")),
        },
        _ => Err(textos::tf("adj_err_field", &[&(campo)])),
    }
}

/// Lista numerada de islotes (filas del mockup): marca ■/□, nº, rango
/// [inicio, fin), sectores, MiB y situación honesta salida de los datos
/// del propio islote. La fila n corresponde a `state.islotes[n-1]`; el
/// click sobre la fila equivale a su nº (paridad de siempre), así que cada
/// islote debe ser UNA fila física: el frame envuelve lo que desborde y una
/// fila partida desplazaría las siguientes, rompiendo esa paridad. Por eso la
/// situación se acorta cuando hace falta — jamás se acortan el nº, el rango
/// ni el tamaño, que son lo que permite atacar el islote.
/// Con la altura conocida (`state.islotes_filas`, T43) la lista sale por
/// páginas y una línea dice cuáles muestra y de cuántas; sin altura que
/// respetar sale entera y no se promete ninguna tecla de página.
pub fn islotes_lines(state: &AppState, islas: &[crate::mapfile::Island]) -> Vec<String> {
    // Ancho útil máximo del frame: ANCHO_MAX (78) − 2 bordes − 1 margen tras ║.
    const ANCHO_FILA: usize = 75;
    let plural = if islas.len() == 1 { textos::t("isl_singular") } else { textos::t("isl_plural") };
    let mut v = vec![textos::tf("isl_title", &[&(islas.len()), &(plural)])];
    // T47: con el mismo mapa, ISLOTES y las «áreas» de `maps status` dan
    // cuentas distintas y en pantalla se leía como contradicción. No lo es:
    // islotes fusiona tramos no-buenos contiguos aunque difiera el estado y
    // traga huecos sin mapear. Se dice aquí, junto al número que sorprende.
    if islas.len() > 1 {
        v.push(textos::t("isl_note_fusion"));
    }
    // T43: con la altura conocida (el renderer la ajusta) la lista sale por
    // páginas y el paginador dice cuántas filas muestra y cuántas hay. Sin
    // altura que respetar (plano) sale la lista entera y no se promete ningún
    // número de página.
    let filas = state.islotes_filas;
    let paginas = if filas > 0 {
        islas.len().div_ceil(filas).max(1)
    } else {
        1
    };
    let pagina = state.islotes_pagina.min(paginas - 1);
    let ini = pagina * filas;
    let fin = if filas > 0 {
        (ini + filas).min(islas.len())
    } else {
        islas.len()
    };
    for (j, isl) in islas[ini..fin].iter().enumerate() {
        let i = ini + j;
        let marcado = state.marcados.contains(&i);
        // Situación en tres longitudes: la llena (la que se prefiere), la media
        // y la esencia. Se pinta la más larga que quepa en la fila.
        let (llena, media, esencia) = if isl.scraped == isl.len {
            (
                if isl.retries_max > 0 {
                    textos::tf("isl_full_scratch", &[&(isl.retries_max)])
                } else {
                    textos::t("isl_full_scratch2")
                },
                if isl.retries_max > 0 {
                    textos::tf("isl_mid_scratch", &[&(isl.retries_max)])
                } else {
                    textos::t("isl_ess_scratch")
                },
                textos::t("isl_ess_scratch"),
            )
        } else if isl.failed == isl.len {
            (
                if isl.retries_max > 0 {
                    textos::tf("isl_full_failed", &[&(isl.retries_max)])
                } else {
                    textos::t("isl_ess_failed")
                },
                if isl.retries_max > 0 {
                    textos::tf("isl_mid_failed", &[&(isl.retries_max)])
                } else {
                    textos::t("isl_ess_failed")
                },
                textos::t("isl_ess_failed"),
            )
        } else {
            let p = isl.failed as f64 * 100.0 / isl.len as f64;
            let q = isl.scraped as f64 * 100.0 / isl.len as f64;
            (
                textos::tf("isl_full_mix", &[&format!("{:.0}", p), &format!("{:.0}", q), &(isl.retries_max)]),
                textos::tf("isl_mid_mix", &[&format!("{:.0}", p), &format!("{:.0}", q)]),
                // la esencia nombra la clase mayoritaria con su proporción
                if isl.failed >= isl.scraped {
                    textos::tf("isl_ess_pend", &[&format!("{:.0}", p)])
                } else {
                    textos::tf("isl_ess_agot", &[&format!("{:.0}", q)])
                },
            )
        };
        let base = textos::tf("isl_row", &[&(if marcado { "■" } else { "□" }), &(i + 1), &(isl.start), &(isl.start + isl.len), &(isl.len), &format!("{:.2}", (isl.len * 512) as f64 / 1_048_576.0)]);
        let situacion = [llena, media, esencia]
            .into_iter()
            .find(|s| base.chars().count() + 3 + s.chars().count() <= ANCHO_FILA)
            .unwrap_or_default();
        v.push(if situacion.is_empty() {
            base
        } else {
            format!("{base} · {situacion}")
        });
    }
    if filas > 0 && paginas > 1 {
        v.push(textos::tf(
            "isl_pager",
            &[&(ini + 1), &fin, &(islas.len()), &(pagina + 1), &paginas],
        ));
    }
    v.push(textos::t("isl_master_note"));
    v
}

// ---------- pasada-ventana derivada de los islotes (RF-9 · M17) ----------

fn nombre_archivo(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Sufijo del artefacto de ventana derivada: sigue el idioma de la interfaz
/// (T44: con la UI inglesa el artefacto salía con nombre español).
fn sufijo_ventana(l: textos::Lang) -> &'static str {
    match l {
        textos::Lang::Es => ".ventana.map",
        textos::Lang::En => ".window.map",
    }
}

/// Deriva la ventana de los islotes marcados. Rechaza con su palabra lo que no
/// puede lanzarse: nada marcado, ninguna entrada pendiente dentro de la
/// ventana, o coordenadas por encima del dominio que esta versión maneja.
pub fn ventana_derivada(
    state: &AppState,
    maestro: &Path,
    mapa: &crate::mapfile::MapFile,
) -> Result<VentanaIslotes, String> {
    let marcados: Vec<&super::app::Islote> = state
        .marcados
        .iter()
        .filter_map(|i| state.islotes.get(*i))
        .collect();
    if marcados.is_empty() {
        return Err(textos::t("wnd_err_none"));
    }
    let start = marcados.iter().map(|i| i.start).min().unwrap_or(0);
    let end = marcados.iter().map(|i| i.end).max().unwrap_or(0);
    if end > u32::MAX as u64 {
        return Err(textos::tf("wnd_err_domain", &[&(end), &(u32::MAX)]));
    }
    let pendientes = [crate::mapfile::MapStatus::Failed, crate::mapfile::MapStatus::Scraped];
    let tramos = mapa.pending_ranges(start, end, &pendientes).len();
    if tramos == 0 {
        return Err(textos::t("wnd_err_no_ranges"));
    }
    let mut artefacto = maestro.to_string_lossy().into_owned();
    artefacto.push_str(sufijo_ventana(textos::lang()));
    Ok(VentanaIslotes {
        start: start as u32,
        end: end as u32,
        sectores: end - start,
        marcados: marcados.len(),
        tramos,
        maestro: maestro.to_path_buf(),
        artefacto: PathBuf::from(artefacto),
    })
}

/// Anuncio de la ventana derivada (ISLOTES → LANZAMIENTO-VENTANA). Como toda
/// fila de pantalla, cada línea cabe en el ancho útil del frame: aquí no hay
/// filas numeradas que el click traduzca, pero el envoltado desalinea el frame.
pub fn ventana_lines(v: &VentanaIslotes, maestro: &Path) -> Vec<String> {
    let marcados = if v.marcados == 1 {
        textos::t("wnd_marked1")
    } else {
        textos::tf("wnd_markedn", &[&(v.marcados)])
    };
    vec![
        textos::tf("wnd_summary", &[&(marcados), &(v.start), &(v.end), &(v.sectores), &format!("{:.2}", v.sectores as f64 * 512.0 / 1_048_576.0)]),
        textos::tf("wnd_ranges", &[&(tramos_pendentes_menu(v.tramos))]),
        textos::t("wnd_master_note"),
        textos::tf("wnd_files", &[&(nombre_archivo(maestro)), &(nombre_archivo(&v.artefacto))]),
        textos::t("wnd_gates"),
        textos::t("wnd_launch"),
    ]
}

fn tramos_pendentes_menu(n: usize) -> String {
    if n == 1 {
        textos::t("wnd_tramo1")
    } else {
        textos::tf("wnd_tramos", &[&(n)])
    }
}

/// Escribe el artefacto derivado: el maestro RECORTADO a la ventana, con la
/// gramática golden de `export_text` (mismos estados, ningún invento). Lo que
/// el maestro declaraba sano sigue declarado sano dentro de la ventana — así
/// el bisturí no barre el terreno sano que quede entre dos islotes marcados.
/// Los huecos del maestro dentro de la ventana se declaran PENDIENTES: es la
/// misma regla con la que ISLOTES los contó (un hueco vale por pendiente);
/// dejarlos sin declarar dejaría un artefacto que el motor rechazaría con
/// razón («sin rangos utilizables»).
pub fn escribir_artefacto_ventana(
    mapa: &crate::mapfile::MapFile,
    v: &VentanaIslotes,
) -> std::io::Result<()> {
    let (a, b) = (v.start as u64, v.end as u64);
    let mut recortado = crate::mapfile::MapFile::new(mapa.sector_count);
    let mut pos = a;
    for e in mapa.entries() {
        if e.start + e.len <= pos {
            continue;
        }
        if e.start >= b {
            break;
        }
        if e.start > pos {
            recortado.set(pos, e.start - pos, crate::mapfile::MapStatus::Failed, 0);
            pos = e.start;
        }
        let desde = e.start.max(a).max(pos);
        let hasta = (e.start + e.len).min(b);
        if hasta > desde {
            recortado.set(desde, hasta - desde, e.status, e.retries);
        }
        pos = (e.start + e.len).max(pos);
    }
    if pos < b {
        recortado.set(pos, b - pos, crate::mapfile::MapStatus::Failed, 0);
    }
    recortado.export_text(&v.artefacto)
}

// ---------- bucle principal de sesión (compartido por los dos renderers) ----------

pub fn run(o: &CommonOpts) -> ExitCode {
    let mut io = TextIO::from_stdin();
    let mut view = TextRenderer;
    run_with(&mut io, &mut view, o)
}

pub fn run_with(io: &mut dyn KeyIO, view: &mut dyn View, o0: &CommonOpts) -> ExitCode {
    let mut o = o0.clone();
    let mut state = AppState::nuevo(vec![], pendientes_from(&o));
    // El panel de ajuste arranca mostrando exactamente lo que la CLI fijó
    // para esta sesión («lo que ves es lo que se aplica»).
    state.ajuste = super::app::Ajuste::desde_opts(&o);

    // Objetivo inicial (T28, campo A1 2026-12-03): los argumentos lo fijan y la
    // ficha/avisos se imprimen en plano; en terminal viva el selector es la
    // pantalla OBJETIVO (bootstrap vivo, sin pregunta plana ni alt-screen
    // abandonada); en degradado/-std el selector sigue siendo plano cocido con
    // re-pregunta (RF-2: semántica 0.7.0).
    let mut ctx_res: Option<Result<Ctx, ExitCode>> = None;
    let mut desde_selector = false;
    if let Some(t) = model::from_opts(&o) {
        view.with_plain(&mut |_v| ctx_res = Some(open_ctx(&mut o, &t)));
    } else if view.viva() {
        // Bootstrap vivo: el frame OBJETIVO es EL selector. El ctx solo se abre
        // tras la elección — antes no hay unidad que abrir.
        state.objetivos = model::detect_list(&list_native_disks(), &o);
        loop {
            let mut lines = objetivo_lines(&state);
            if state.objetivos.is_empty() {
                lines.insert(1, textos::t("rt_no_native"));
            }
            view.show_screen(&textos::t("scr_objetivo"), &lines);
            let key = match io.read_key(&textos::t("rt_choose_r")) {
                Some(k) => k,
                None => return ExitCode::SUCCESS, // terminal cerrado
            };
            match key {
                Key::Char('q') | Key::Char('Q') | Key::Num(0) | Key::Esc => {
                    // Nada elegido, nada que hacer: salida limpia.
                    return ExitCode::SUCCESS;
                }
                Key::Char('r') => {
                    match ask(io, &textos::t("rt_path_q")) {
                        Some(line) => {
                            if es_retroceso(&line) {
                                continue; // Esc en el prompt vivo = cancelar
                            }
                            match model::parse_objective(&line) {
                                Some(t) => {
                                    state.objetivos.push(model::describe(&t, Some(o.id), &o.log_dir));
                                    state.objetivo = state.objetivos.len() - 1;
                                    break;
                                }
                                None => println_safe!("{}", textos::tf("rt_bad_unit", &[&(line)])),
                            }
                        }
                        None => return ExitCode::SUCCESS,
                    }
                }
                Key::Num(n) if n >= 1 && n <= state.objetivos.len() => {
                    state.objetivo = n - 1;
                    break;
                }
                _ => {}
            }
        }
        desde_selector = true;
        let sel = state.objetivos[state.objetivo].objective.clone();
        view.with_plain(&mut |_v| ctx_res = Some(open_ctx(&mut o, &sel)));
    } else {
        let mut salir = false;
        view.with_plain(&mut |_v| {
            let disks = print_native_disks();
            // Selector plano con re-pregunta (campo A1): entrada inválida avisa
            // y reintenta; línea vacía (p. ej. tras un Ctrl+C que ya solo marca
            // la bandera) vuelve al prompt; EOF sale limpio.
            let mut elegido = None;
            loop {
                match ask(io, &textos::t("rt_unit_q")) {
                    None => break,
                    Some(line) => {
                        // El vivo entrega ESC y Ctrl+C como «esc» y bajo
                        // with_plain (canonical) la tecla física llega como byte
                        // de control; «q»/«0» son la salida global del menú.
                        let t = line.trim().to_ascii_lowercase();
                        if t == "esc" || t == "\u{1b}" || t == "q" || t == "0" {
                            salir = true;
                            break;
                        }
                        if t.is_empty() {
                            continue;
                        }
                        match model::resolve_objective(&line, &disks) {
                            Some(ob) => {
                                elegido = Some(ob);
                                break;
                            }
                            None => {
                                eprintln_safe!("{}", textos::tf("rt_bad_unit", &[&(line)]));
                            }
                        }
                    }
                }
            }
            if let Some(ob) = &elegido {
                ctx_res = Some(open_ctx(&mut o, ob));
            }
        });
        if salir {
            return ExitCode::SUCCESS;
        }
    }
    let mut ctx = match ctx_res {
        Some(Ok(c)) => c,
        Some(Err(code)) => return code,
        None => return ExitCode::SUCCESS, // EOF sin objetivo
    };

    state.objetivos = objetivos_for(&o, &ctx);
    // Sincronización única (T28): lo elegido —bootstrap o selector plano— o lo
    // traído por argumentos es el objetivo activo y es el que va marcado con ▶.
    if let Some(i) = state.objetivos.iter().position(|m| m.objective == ctx.target) {
        state.objetivo = i;
    }
    if model::from_opts(o0).is_some() || desde_selector {
        // Objetivo ya fijado: entrada directa al menú; OBJETIVO queda 'o'.
        state.ir_a_casa();
    }
    // Lo que dejó la última pasada, para que el cierre pueda decirlo.
    let mut ultimo: Option<ResumenCierre> = None;
    // Motivo visible del último rechazo en el panel de ajuste: se pinta
    // dentro del frame (un redraw jamás debe borrar un rechazo sin decirlo).
    let mut nota_ajuste: Option<String> = None;
    // Lo mismo para el tropiezo en ISLOTES (campo D): la lista se repinta en
    // cada tecleo, así que el aviso viaja con ella en lugar de imprimirse suelto
    // — y descuenta su fila, para que la página no se corte por encima de lo que
    // cabe cuando hay un aviso en pantalla.
    let mut nota_islotes: Option<String> = None;

    loop {
        // La ventana derivada de los islotes marcados vive solo el trayecto
        // ISLOTES → VENTANA → LANZAMIENTO → EJECUCIÓN. Fuera de ese trayecto se
        // descarta: una ventana no puede sobrevolar hasta otra pasada.
        if !matches!(state.screen, Screen::IslotesVentana | Screen::Launch(_)) {
            state.ventana = None;
        }
        if state.screen != Screen::Islotes {
            nota_islotes = None;
        }
        match state.screen {
            Screen::Objetivo => {
                state.objetivos = objetivos_for(&o, &ctx);
                let lines = objetivo_lines(&state);
                view.show_screen(&textos::t("scr_objetivo"), &lines);
                let key = match io.read_key(&textos::t("rt_choose_r")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                if key == Key::Char('r') {
                    match ask(io, &textos::t("rt_path_q")) {
                        Some(line) => {
                            if es_retroceso(&line) {
                                // Esc en el prompt vivo = cancelar (jamás una ruta)
                            } else {
                                match model::parse_objective(&line) {
                                    Some(t) => {
                                        view.with_plain(&mut |_v| try_change_target(&mut o, &mut ctx, t.clone()))
                                    }
                                    None => println_safe!("{}", textos::tf("rt_bad_unit", &[&(line)])),
                                }
                            }
                        }
                        None => return ExitCode::SUCCESS,
                    }
                    continue;
                }
                let before = state.objetivo;
                let tr = state.next(key);
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if matches!(tr, Transition::Volver) && state.objetivo != before {
                    let sel = state.objetivos[state.objetivo].objective.clone();
                    view.with_plain(&mut |_v| try_change_target(&mut o, &mut ctx, sel.clone()));
                }
            }
            Screen::HomeSimple | Screen::HomeExpert => {
                let expert = state.screen == Screen::HomeExpert;
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(if expert { home_expert_lines() } else { home_simple_lines() });
                let titulo = if expert { textos::t("scr_expert") } else { textos::t("scr_simple") };
                view.show_screen(&titulo, &lines);
                let key = match io.read_key(&textos::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if state.take_aviso_bad() {
                    view.nota(&textos::t("rt_bad_option"));
                }
            }
            Screen::Group(g) => {
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(group_lines(g));
                view.show_screen(&textos::t("scr_group"), &lines);
                let key = match io.read_key(&textos::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if state.take_aviso_bad() {
                    view.nota(&textos::t("rt_bad_option"));
                }
            }
            Screen::Launch(a) => {
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(launch_lines(&state, &ctx, &o, a, state.ventana.as_ref()));
                view.show_screen(&textos::tf("scr_launch", &[&(action_label(a))]), &lines);
                let key = match io.read_key(&textos::t("rt_exec_q")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if state.take_aviso_bad() {
                    view.nota(&textos::t("rt_bad_option"));
                }
                match tr {
                    Transition::Ejecutar(a2) => {
                        view.with_plain(&mut |v| {
                            launch_action(io, v, &mut o, &mut ctx, &mut state, a2, &mut ultimo)
                        });
                    }
                    Transition::PedirPalabra { accion: _, es, en } => {
                        let prompt = textos::tf("rt_word_q", &[&(es), &(en)]);
                        let Some(word) = ask(io, &prompt) else {
                            return ExitCode::SUCCESS;
                        };
                        match state.confirmar(&word) {
                            Transition::Ejecutar(a2) => view.with_plain(&mut |v| {
                                launch_action(io, v, &mut o, &mut ctx, &mut state, a2, &mut ultimo)
                            }),
                            _ => println_safe!("{}", textos::t("rt_no_confirm")),
                        }
                    }
                    Transition::PedirSobreescritura(_) => {
                        let Some(ans) = ask(io, &textos::t("rt_overwrite_q")) else {
                            return ExitCode::SUCCESS;
                        };
                        let yes = ans.trim().eq_ignore_ascii_case("y");
                        if let Transition::Ejecutar(a2) = state.confirmar_sobreescritura(yes) {
                            view.with_plain(&mut |v| {
                                launch_action(io, v, &mut o, &mut ctx, &mut state, a2, &mut ultimo)
                            });
                        }
                    }
                    Transition::Salir => return ExitCode::SUCCESS,
                    _ => {}
                }
            }
            Screen::Reanudar => {
                state.pendientes = pendientes_from(&o);
                let mut lines = vec![objective_bar(&ctx)];
                lines.extend(reanudar_lines(&state));
                view.show_screen(&textos::t("scr_reanudar"), &lines);
                let key = match io.read_key(&textos::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                let tr = state.next(key);
                if matches!(tr, Transition::Salir) {
                    return ExitCode::SUCCESS;
                }
                if matches!(tr, Transition::Ir(Screen::Launch(Action::Reanudar))) {
                    // cambiar de unidad si el checkpoint es de otra
                    if let Some(u) = state.reanudar_unit {
                        if u != o.id {
                            let t = Objective::Raw(PathBuf::from(crate::source::RawDisk::native_name(u)));
                            view.with_plain(&mut |_v| try_change_target(&mut o, &mut ctx, t.clone()));
                            // la oferta debe traer el checkpoint de la unidad elegida
                            ctx.pending = load_pending(&o.log_dir, u).ok().flatten();
                        }
                    }
                }
                if state.take_aviso_bad() {
                    view.nota(&textos::t("rt_bad_option"));
                }
            }
            Screen::Ajuste => {
                // Panel global del motor: cada edición pasa por las mismas
                // validaciones y topes que aplicaría la CLI (ajuste_edit).
                let solido = crate::engine::media_is_solid(ctx.media);
                let dominio = ctx.total as u64;
                let mut lines = vec![objective_bar(&ctx)];
                if let Some(n) = &nota_ajuste {
                    lines.push(format!("⚠ {n}"));
                }
                lines.extend(ajuste_lines(&state, solido));
                view.show_screen(&textos::t("scr_ajuste"), &lines);
                let line = match ask(io, &textos::t("rt_ajuste_q")) {
                    Some(l) => l,
                    None => return ExitCode::SUCCESS,
                };
                if line.trim().is_empty() || es_retroceso(&line) {
                    state.next(Key::Esc);
                    nota_ajuste = None;
                    continue;
                }
                let mut parts = line.split_whitespace();
                let campo = parts.next().unwrap_or("");
                let args: Vec<&str> = parts.collect();
                // T29 (RF-5): pulsar un campo solo (número o nombre) abre su
                // pantalla intermedia de opciones; ya no es un error.
                if args.is_empty() {
                    if let Some(nn) = ajuste_campo_numero(campo) {
                        state.ir(Screen::AjusteCampo(nn));
                        nota_ajuste = None;
                        continue;
                    }
                }
                match ajuste_edit(&mut state, campo, &args, solido, dominio) {
                    Ok(()) => nota_ajuste = None,
                    Err(e) => nota_ajuste = Some(e),
                }
            }
            Screen::AjusteCampo(n) => {
                // Pantalla intermedia por campo (T29, RF-5): los valores
                // cerrados se eligen en un menú (tecla o clic sobre la fila,
                // click≡tecla; el actual resaltado ▶). Los valores libres
                // (6 bloque/reintentos, 7 ventana) viajan inline con la
                // gramática de la CLI. Vacío o Esc vuelve al panel sin cambiar
                // nada; cada aplicación reentra el subpanel con el actual.
                let solido = crate::engine::media_is_solid(ctx.media);
                let dominio = ctx.total as u64;
                let mut lines = vec![objective_bar(&ctx)];
                if let Some(nn) = &nota_ajuste {
                    lines.push(format!("⚠ {nn}"));
                }
                lines.extend(ajuste_campo_lines(&state, n, solido, dominio));
                view.show_screen(&textos::t("scr_ajuste"), &lines);
                let opts = ajuste_opciones(n, solido);
                if opts.is_empty() {
                    let line = match ask(io, &textos::t("adj_campo_q")) {
                        Some(l) => l,
                        None => return ExitCode::SUCCESS,
                    };
                    let t = line.trim();
                    if t.is_empty() || es_retroceso(t) {
                        state.next(Key::Esc);
                        nota_ajuste = None;
                        continue;
                    }
                    let args: Vec<&str> = t.split_whitespace().collect();
                    // ventana: un 0 solo = mapa completo (misma semántica que
                    // la fila 7 del panel)
                    let args: Vec<&str> =
                        if n == 7 && args.as_slice() == ["0"] { Vec::new() } else { args };
                    match ajuste_edit(&mut state, &n.to_string(), &args, solido, dominio) {
                        Ok(()) => nota_ajuste = None,
                        Err(e) => nota_ajuste = Some(e),
                    }
                    continue;
                }
                let key = match io.read_key(&textos::t("rt_choose")) {
                    Some(k) => k,
                    None => return ExitCode::SUCCESS,
                };
                match key {
                    Key::Num(k) if k >= 1 && k <= opts.len() => {
                        match ajuste_edit(
                            &mut state,
                            &n.to_string(),
                            &[&opts[k - 1]],
                            solido,
                            dominio,
                        ) {
                            Ok(()) => nota_ajuste = None,
                            Err(e) => nota_ajuste = Some(e),
                        }
                    }
                    Key::Esc => {
                        state.next(Key::Esc);
                        nota_ajuste = None;
                    }
                    _ => {}
                }
            }
            Screen::ViewerFs => {
                view.with_plain(&mut |_v| {
                    run_fs_viewer(io, &o);
                    pause_view(io);
                });
                state.next(Key::Esc);
            }
            Screen::ViewerMaps(item) => {
                if item == super::app::MapasItem::Surfmap {
                    // Lanzamiento ligero (como lo fija la máquina): la pantalla
                    // lo anuncia y Enter lo lanza; el HTML se muestra tal cual.
                    let lines = vec![
                        objective_bar(&ctx),
                        textos::t("rt_surf_ann"),
                        textos::t("rt_surf_dom"),
                        textos::t("rt_launch_keys2"),
                    ];
                    view.show_screen(&textos::t("scr_maps_surf"), &lines);
                    let key = match io.read_key(&textos::t("rt_launch_q2")) {
                        Some(k) => k,
                        None => return ExitCode::SUCCESS,
                    };
                    match state.next(key) {
                        Transition::EjecutarLigero(super::app::Action::Surfmap) => {
                            view.with_plain(&mut |_v| {
                                let _ = run_maps_view(io, &o, super::app::MapasItem::Surfmap);
                                pause_view(io);
                            });
                            state.next(Key::Esc);
                        }
                        Transition::Salir => return ExitCode::SUCCESS,
                        _ => {}
                    }
                } else {
                    // stats/diff/export/import: pantalla = resultado, por los
                    // mismos verbos y la misma gramática de `regrow maps`.
                    view.with_plain(&mut |_v| {
                        let _ = run_maps_view(io, &o, item);
                        pause_view(io);
                    });
                    state.next(Key::Esc);
                }
            }
            Screen::ViewerSmart(item) => match item {
                super::app::SmartItem::Smart => {
                    // La pantalla ES el resultado: la misma gramática (y el
                    // mismo código) que `regrow smart`, bajando a pantalla
                    // normal como toda salida del motor.
                    view.with_plain(&mut |_v| {
                        let _ = run_smart_view(&o);
                        pause_view(io);
                    });
                    state.next(Key::Esc);
                }
                super::app::SmartItem::Selftest => {
                    // Primero el registro de smartctl, tal cual; la letra
                    // inicia o aborta y la pantalla se reentra con el
                    // registro ya actualizado.
                    view.with_plain(&mut |_v| {
                        let _ = run_selftest_view(&o, None);
                        pause_view(io);
                    });
                    let lines = vec![
                        textos::t("st_selftest_keys"),
                        textos::t("st_selftest_note"),
                        textos::t("esc_back"),
                    ];
                    view.show_screen(&textos::t("scr_selftest"), &lines);
                    let key = match io.read_key(&textos::t("rt_letter_q")) {
                        Some(k) => k,
                        None => return ExitCode::SUCCESS,
                    };
                    match state.next(key) {
                        Transition::EjecutarLigero(Action::Selftest(k)) => {
                            view.with_plain(&mut |_v| {
                                let _ = run_selftest_view(&o, Some(k));
                                pause_view(io);
                            });
                        }
                        Transition::Salir => return ExitCode::SUCCESS,
                        _ => {}
                    }
                }
            },
            Screen::IslotesVentana => {
                // Anuncio de la ventana derivada de los islotes marcados: aquí
                // NO se escribe nada todavía (el artefacto se materializa al
                // lanzar). El maestro solo se lee, como en la lista.
                let derivada: Option<Result<VentanaIslotes, String>> = o.map_path.as_ref().map(|mp| {
                    match crate::mapfile::MapFile::load(mp) {
                        Ok(mapa) => ventana_derivada(&state, mp, &mapa),
                        Err(e) => Err(textos::tf("rt_map_read_err", &[&(e)])),
                    }
                });
                match derivada {
                    Some(Ok(v)) => {
                        let mut lines = vec![objective_bar(&ctx)];
                        lines.extend(ventana_lines(&v, o.map_path.as_ref().unwrap()));
                        view.show_screen(&textos::t("scr_islotes_ventana"), &lines);
                        let key = match io.read_key(&textos::t("rt_wnd_launch_q")) {
                            Some(k) => k,
                            None => return ExitCode::SUCCESS,
                        };
                        // Enter enmarca la ventana del lanzamiento que sigue;
                        // Esc la descarta antes de que se escriba un solo byte.
                        state.ventana = (key == Key::Enter).then_some(v);
                        if matches!(state.next(key), Transition::Salir) {
                            return ExitCode::SUCCESS;
                        }
                    }
                    Some(Err(e)) => {
                        view.show_screen(
                            &textos::t("scr_islotes_ventana"),
                            &[objective_bar(&ctx), e, textos::t("esc_back_list")],
                        );
                        match io.read_key(&textos::t("esc_back_q")) {
                            Some(k) => {
                                state.ventana = None;
                                if matches!(state.next(k), Transition::Salir) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                    None => {
                        view.show_screen(
                            &textos::t("scr_islotes_ventana"),
                            &[
                                objective_bar(&ctx),
                                textos::t("wnd_need_map"),
                                textos::t("esc_back"),
                            ],
                        );
                        match io.read_key(&textos::t("esc_back_q")) {
                            Some(k) => {
                                state.ventana = None;
                                if matches!(state.next(k), Transition::Salir) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                }
            }
            Screen::Islotes => {
                // Lista viva sobre el mapfile de la pasada (solo lectura del
                // maestro): nº marca/desmarca (click equivale), l abre el
                // anuncio de la ventana derivada, Esc vuelve.
                // T34: si el operador no señaló ningún mapa, la lista intenta
                // el que la pasada dejó junto al objetivo y lo dice en pantalla.
                let mut heredado: Option<PathBuf> = None;
                if o.map_path.is_none() {
                    if let Some(m) = mapa_heredado(&ctx.target) {
                        o.map_path = Some(m.clone());
                        heredado = Some(m);
                    }
                }
                let islas_res: Option<Result<Vec<crate::mapfile::Island>, String>> = o
                    .map_path
                    .as_ref()
                    .map(|p| crate::mapfile::MapFile::load(p).map(|m| m.islands()).map_err(|e| e.to_string()));
                match islas_res {
                    Some(Ok(islas)) => {
                        state.islotes = islas
                            .iter()
                            .map(|i| super::app::Islote {
                                start: i.start,
                                end: i.start + i.len,
                            })
                            .collect();
                        // T43: el renderer, que es el único que conoce la
                        // pantalla, dice cuántas filas de datos caben: al cuerpo
                        // del frame se le descuentan la barra del objetivo, el
                        // título, la nota del maestro y el paginador (reservado
                        // con una fila testigo: cuesta una fila cuando la lista
                        // cabe entera y no hace falta paginar — jamás miente).
                        // Lo que se hereda del mapfile (T34) también cuenta.
                        let bar = objective_bar(&ctx);
                        let plural = if islas.len() == 1 {
                            textos::t("isl_singular")
                        } else {
                            textos::t("isl_plural")
                        };
                        let titulo = textos::tf("isl_title", &[&(islas.len()), &plural]);
                        let nota = textos::t("isl_master_note");
                        let mut acompañantes: Vec<String> =
                            vec![bar, titulo, nota, "x".to_string()];
                        if islas.len() > 1 {
                            // T47: la nota de fusión ocupa su propia fila
                            acompañantes.push("x".to_string());
                        }
                        if let Some(m) = &heredado {
                            acompañantes.push(textos::tf("rt_map_adopted", &[&(m.display())]));
                        }
                        if let Some(nn) = &nota_islotes {
                            acompañantes.push(nn.clone());
                        }
                        let acompañan: Vec<&str> =
                            acompañantes.iter().map(|s| s.as_str()).collect();
                        state.ajustar_islotes(view.filas_para(&acompañan).unwrap_or(0));
                        let mut lines = vec![acompañantes[0].clone()];
                        if let Some(m) = &heredado {
                            lines.push(textos::tf("rt_map_adopted", &[&(m.display())]));
                        }
                        lines.extend(islotes_lines(&state, &islas));
                        if let Some(nn) = &nota_islotes {
                            lines.push(nn.clone());
                        }
                        view.show_screen(&textos::t("scr_islotes"), &lines);
                        let key = match io.read_key(&textos::t("rt_isl_q")) {
                            Some(k) => k,
                            None => return ExitCode::SUCCESS,
                        };
                        // híbrido T43: un dígito suelto por teclado abre la
                        // fila numérica y permite escribir 147; el Enter lo
                        // cierra y la Esc lo abandona volviendo, sin Enter.
                        // El click ya trae el número completo (paridad RF-3).
                        let tecleo = match key {
                            Key::Num(n) if n >= 1 && !io.tras_clic() && n <= 9 => {
                                match io.read_number_from(&textos::t("rt_isl_num_q"), n) {
                                    Some(m) => Key::Num(m),
                                    None => Key::Esc,
                                }
                            }
                            k => k,
                        };
                        // «q» es salida desde TODAS las pantallas (flujo §4): una
                        // sección que la descarta repinta y vuelve a esperar, que es
                        // lo que hacía «q» en ISLOTES (campo D).
                        if matches!(state.next(tecleo), Transition::Salir) {
                            return ExitCode::SUCCESS;
                        }
                        // Campo D: el tropiezo se cuece en el frame siguiente (T41)
                        // y, si fue un número, dice qué filas existen en lugar del
                        // «invalid option» genérico.
                        nota_islotes = match (state.take_aviso_bad(), tecleo) {
                            (true, Key::Num(n)) => {
                                Some(textos::tf("isl_bad_num", &[&(n), &(state.islotes.len())]))
                            }
                            (true, _) => Some(textos::t("rt_bad_option")),
                            (false, _) => None,
                        };
                    }
                    Some(Err(e)) => {
                        view.show_screen(
                            &textos::t("scr_islotes"),
                            &[
                                objective_bar(&ctx),
                                textos::tf("isl_map_read_err", &[&(e)]),
                                textos::t("esc_back"),
                            ],
                        );
                        match io.read_key(&textos::t("esc_back_q")) {
                            Some(k) => {
                                if matches!(state.next(k), Transition::Salir) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                    None => {
                        let mut lines = vec![objective_bar(&ctx)];
                        lines.extend(islotes_sin_mapfile(&state));
                        lines.push(textos::t("esc_back"));
                        view.show_screen(&textos::t("scr_islotes"), &lines);
                        match io.read_key(&textos::t("esc_back_q")) {
                            Some(k) => {
                                if matches!(state.next(k), Transition::Salir) {
                                    return ExitCode::SUCCESS;
                                }
                            }
                            None => return ExitCode::SUCCESS,
                        }
                    }
                }
            }
            Screen::Estado => {
                view.with_plain(&mut |_v| {
                    println_safe!("{}", objective_bar(&ctx));
                    statistics(io, &o);
                    pause_view(io);
                });
                state.next(Key::Esc);
            }
            Screen::DriveMap => {
                view.with_plain(&mut |_v| {
                    println_safe!("{}", objective_bar(&ctx));
                    statistics(io, &o);
                    pause_view(io);
                });
                state.next(Key::Esc);
            }
            Screen::Cierre { pendientes } => {
                // El vivo pinta el cierre con el resumen de la pasada y espera la
                // tecla; el renderer de texto no pinta nada (su resumen ya se
                // imprimió) y conserva el flujo de teclas de siempre.
                match view.show_cierre(&textos::t("scr_cierre"), &cierre_lines(ultimo.as_ref(), pendientes)) {
                    Some(k) => {
                        if matches!(state.next(k), Transition::Salir) {
                            return ExitCode::SUCCESS;
                        }
                        // la máquina ya encamina: con pendientes → ISLOTES
                        // (lectura del mapa, jamás edición del maestro); sin
                        // ellas, la casa de cada modo.
                    }
                    None => {
                        // renderer de texto: la tecla es la decisión de la
                        // máquina sobre su propio cierre
                        state.next(if pendientes { Key::Enter } else { Key::Esc });
                    }
                }
            }
            Screen::Run | Screen::Pause => {
                // la pasada es síncrona todavía (el panel vivo de progreso con
                // hilo llega en T12/T13); aquí se degrada a volver al menú
                state.next(Key::Esc);
            }
        }
    }
}

/// Ejecuta la decisión Ejecutar(action): forenses aparte y pasadas por el
/// pipeline idéntico al 0.7.0.
fn launch_action(
    io: &mut dyn KeyIO,
    view: &mut dyn View,
    o: &mut CommonOpts,
    ctx: &mut Ctx,
    state: &mut AppState,
    a: Action,
    ultimo: &mut Option<ResumenCierre>,
) {
    match a {
        Action::Recover => {
            run_recover_view(io, o, state.recover_mode);
            state.next(Key::Esc);
        }
        Action::Speedtest => {
            // No es un modo del motor: cronómetro puro de solo lectura, por el
            // mismo camino que la CLI (build_opts dentro). El ajuste del panel
            // se aplica como en cualquier pasada; el dominio es rango o ventana
            // (si la CLI no lo fijó con --start/--end, se pregunta). Todo el
            // trámite viaja EN plano (campo A2): preguntas con la gramática de
            // la CLI, resumen visible hasta el Enter del operador.
            let total64 = ctx.total as u64;
            view.with_plain(&mut |_v| {
                let mut oo = opts_efectivos(o, &state.ajuste, None);
                if oo.start == 0 && oo.end.is_none() {
                    let start = match ask_sector(io, &textos::t("rt_first_q"), 0, total64) {
                        Some(v) => v,
                        None => return,
                    };
                    let end = match ask_sector(io, &textos::t("rt_last_q"), total64, total64) {
                        Some(v) => v,
                        None => return,
                    };
                    oo.start = start.min(u32::MAX as u64) as u32;
                    oo.end = Some(end.min(u32::MAX as u64) as u32);
                }
                let _ = run_speedtest_view(&mut oo, state.speed_seek);
                pause_view(io);
            });
            state.next(Key::Esc);
        }
        _ => {
            // T33: si la pausa pidió cambiar rango, este lanzamiento pregunta el
            // rango (con el cursor como default); la promesa es de una vuelta.
            let reprogramar = std::mem::take(&mut state.reprogramar_rango);
            let intencion = IntencionLanzamiento {
                action: a,
                ajuste: &state.ajuste,
                ventana: state.ventana.as_ref(),
                reprogramar,
            };
            let vista = match run_pipeline(io, view, o, ctx, &intencion) {
                Some(v) => v,
                None => {
                    // declinado o interrumpido antes de ejecutar: volver al menú,
                    // como el `continue` del bucle 0.7.0
                    state.next(Key::Esc);
                    return;
                }
            };
            *ultimo = Some(ResumenCierre {
                lineas: vista.resumen,
                abortada: vista.code != ExitCode::SUCCESS,
            });
            // Si la pausa pidió cambiar rango o modo, el checkpoint YA lo escribió
            // el motor al abortar: lo único que cambia es adónde vuelve el menú.
            if state.pausa_salida(vista.post).is_some() {
                return;
            }
            // El cierre dice la verdad del maestro: la pasada-ventana reparó su
            // tramo en el artefacto derivado y el maestro no cambió — si allí
            // siguen habiendo islotes, el cierre los ofrece (ISLOTES) en lugar de
            // afirmar que no queda nada pendiente.
            let maestro_con_islas = maestro_pendiente(state.ventana.as_ref());
            if maestro_con_islas {
                println_safe!("{}", textos::t("rt_master_still"));
            }
            // T34: si la pasada dejó su mapfile al lado del objetivo, el menú
            // lo hereda — los visores de MAPAS e ISLOTES trabajan sobre él sin
            // que nadie tenga que recordarlo — y el heredado se nombra.
            if o.map_path.is_none() {
                if let Some(m) = mapa_heredado(&ctx.target) {
                    o.map_path = Some(m.clone());
                    view.nota(&textos::tf("rt_map_adopted", &[&(m.display())]));
                }
            }
            state.fin_pasada(ctx.pending.is_some() || maestro_con_islas);
        }
    }
}

/// ¿El mapa maestro sigue declarando islotes pendientes? La pasada-ventana
/// annotate en su artefacto, jamás en el maestro, así que lo que el maestro
/// declaraba sigue ahí: el cierre necesita saberlo para no decir «no queda nada
/// pendiente» mientras el trabajo del maestro continúa. Sin maestro legible no
/// se puede afirmar nada: se ofrece ISLOTES, que dice la palabra honesta.
/// El mapfile que la pasada dejó para este objetivo (T34): las mismas
/// convenciones de nombre que la CLI (`<imagen-destino>.map` del rescate y el
/// relleno, `<imagen>.clone.map` de la copia). Solo se hereda el que EXISTE
/// junto al objetivo: un mapa jamás se inventa. Un disco crudo no tiene
/// convención de nombre, así que ahí no hay nada que heredar.
pub fn mapa_heredado(target: &super::model::Objective) -> Option<PathBuf> {
    let p = match target {
        Objective::Image(p) => p,
        Objective::Raw(_) => return None,
    };
    for suf in [".map", ".clone.map"] {
        let cand = PathBuf::from(format!("{}{}", p.to_string_lossy(), suf));
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

/// Lo que ISLOTES dice cuando no tiene mapfile que leer (T34): depende de lo
/// que la pasada registró. Cerró limpia → la palabra honesta («no damage
/// recorded»); quedó daño → se dice cómo señalar el mapa; sin pasada reciente
/// no se afirma nada y queda la pista de siempre.
pub fn islotes_sin_mapfile(state: &AppState) -> Vec<String> {
    match state.danos_registrados {
        Some(false) => vec![textos::t("isl_no_damage")],
        _ => vec![textos::t("isl_need_map")],
    }
}

pub fn maestro_pendiente(ventana: Option<&VentanaIslotes>) -> bool {
    ventana
        .map(|w| match crate::mapfile::MapFile::load(&w.maestro) {
            Ok(m) => !m.islands().is_empty(),
            Err(_) => true,
        })
        .unwrap_or(false)
}

fn try_change_target(o: &mut CommonOpts, ctx: &mut Ctx, t: Objective) {
    match open_ctx(o, &t) {
        Ok(new) => *ctx = new,
        Err(_) => println_safe!("{}", textos::t("rt_target_kept")),
    }
}

pub fn objetivos_for(o: &CommonOpts, ctx: &Ctx) -> Vec<super::model::MediaInfo> {
    let natives = list_native_disks();
    let mut list = model::detect_list(&natives, o);
    // garantizar que el objetivo activo esté en la lista aunque no venga de opts
    if !list.iter().any(|m| m.objective == ctx.target) {
        list.push(model::describe(&ctx.target, Some(o.id), &o.log_dir));
    }
    list
}

pub fn pendientes_from(o: &CommonOpts) -> Vec<super::app::Pendiente> {
    list_pending(&o.log_dir)
        .into_iter()
        .map(|(unit, cp)| super::app::Pendiente {
            unit,
            accion: Action::from_run_mode(cp.mode),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menucore::app::MapasItem;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("regrow_render_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn run_cursor(data: std::io::Cursor<&'static [u8]>, o: &CommonOpts) -> ExitCode {
        let mut io = TextIO::from_cursor(data);
        let mut view = TextRenderer;
        run_with(&mut io, &mut view, o)
    }

    fn opts(image: PathBuf, dir: &PathBuf, id: u32) -> CommonOpts {
        CommonOpts {
            image: Some(image),
            raw: None,
            dev: None,
            start: 0,
            end: None,
            id,
            id_explicit: true,
            log_dir: dir.join("diskstats"),
            no_log: false,
            merge: false,
            delay_ms: 500,
            bands: Some([5, 20, 50, 500]),
            allow_data_loss: false,
            backup_dir: None,
            prescan: false,
            no_prescan: false,
            no_prefetch: false,
            jobs: None,
            bulk: None,
            resume: false,
            max_temp: None,
            sync: None,
            compare: None,
            ssd_wear_ok: false,
            block: crate::rescue::RESCUE_BLOCK_DEFAULT,
            retries: crate::rescue::RESCUE_RETRIES_DEFAULT,
            retry_wait: 2,
            reverse: true,
            map_path: None,
            backup_file: None,
            no_backup: false,
            export_map: None,
            import_map: None,
            fill_from: None,
            donor_map: None,
            allow_zeros: false,
            rate_limit: None,
            min_read_rate: crate::rescue::MinRate::Off,
            max_error_rate: None,
            requeue: false,
            preview: None,
            log_rates: None,
            from: None,
            verify: false,
            timeout_secs: 30,
            seek: false,
            generate_map: false,
            skip_adaptive: false,
            yes: false,
            sectors: None,
            cells: crate::surfmap::SURFMAP_DEFAULT_CELLS,
            out_path: None,
            lang: None,
        }
    }

    #[test]
    fn el_cierre_del_panel_dice_veredicto_resumen_y_checkpoint() {
        let r = ResumenCierre {
            lineas: vec![
                "inspeccionados 1024 · dañados detectados 2 · recuperados 2".to_string(),
                "durabilidad: 39 descargas (813 ms de coste medido)".to_string(),
            ],
            abortada: true,
        };
        let txt = cierre_lines(Some(&r), true).join("\n");
        assert!(txt.contains("INTERRUPTED PASS"), "{txt}");
        assert!(
            !txt.contains("COMPLETE PASS"),
            "no se declara un final que no ocurrió: {txt}"
        );
        // el resumen es el del motor: los números viajaron sin reinventarse
        assert!(txt.contains("inspeccionados 1024"), "{txt}");
        assert!(txt.contains("durabilidad: 39 descargas"), "{txt}");
        assert!(txt.contains("resume checkpoint"), "{txt}");

        // sin reporte (camino degradado): no se inventan contadores
        let txt2 = cierre_lines(None, true).join("\n");
        assert!(txt2.contains("resume checkpoint"), "{txt2}");
        assert!(!txt2.contains("inspeccionados"), "sin reporte no hay números: {txt2}");

        // pasada completa: no se promete una reanudación que no existe
        let completo = ResumenCierre {
            lineas: vec!["inspeccionados 64".to_string()],
            abortada: false,
        };
        let txt3 = cierre_lines(Some(&completo), false).join("\n");
        assert!(txt3.contains("COMPLETE PASS"), "{txt3}");
        assert!(txt3.contains("nothing remains pending"), "{txt3}");
        assert!(!txt3.contains("resume checkpoint"), "{txt3}");
    }

    #[test]
    fn la_vista_de_texto_no_aade_pantalla_al_cierre() {
        // El renderer de texto responde None: su resumen ya se imprimió y su
        // flujo de teclas (los tests scripted heredados de 0.7.0) no cambia.
        struct SoloTexto;
        impl View for SoloTexto {
            fn show_screen(&mut self, _t: &str, _l: &[String]) {}
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
        }
        let mut v = SoloTexto;
        assert_eq!(v.show_cierre("PASS CLOSE", &cierre_lines(None, false)), None);
    }

    #[test]
    fn los_prompts_dejan_hueco_antes_de_la_respuesta() {
        // Campo A4 (2026-12-04): la respuesta pegada al texto fijo del prompt
        // salía ilegible («…changing0 2621440»).
        assert_eq!(prompt_gap("Esc: back"), "Esc: back ");
        assert_eq!(
            prompt_gap("setting (empty = apply and go back): "),
            "setting (empty = apply and go back): ",
            "un prompt que ya cierra con hueco no lo duplica"
        );
    }

    /// T41 (campo C 2026-12-04): el gate de durabilidad rechaza «yy»/vacío
    /// (paridad CLI estricta: solo «y» exacto sigue) y LAUNCH ignora teclas
    /// sin papel. Ambas cancelaciones eran SILENCIOSAS: el operador volvía
    /// al menú sin saber qué pasó. Rojo demostrado aquí; verde cuando viajen
    /// por `View::nota` (el vivo la pinta en el siguiente frame).
    #[test]
    fn el_gate_declinado_y_la_tecla_suelta_dejan_aviso() {
        struct VistaNotas {
            notas: Vec<String>,
        }
        impl View for VistaNotas {
            fn show_screen(&mut self, _t: &str, _l: &[String]) {}
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
            fn nota(&mut self, text: &str) {
                self.notas.push(text.to_string());
            }
        }
        let dir = temp_dir("t41");
        let image = dir.join("img.raw");
        fs::write(&image, vec![0xA5u8; 16 * 1024]).unwrap();
        let o = opts(image.clone(), &dir, 1);

        // «yy» (doble pulsación/autorepeat) en el gate: NO y hay que decirlo
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"3\n\nyy\nq\n"[..]));
        let mut v = VistaNotas { notas: vec![] };
        assert_eq!(run_with(&mut io, &mut v, &o), ExitCode::SUCCESS);
        assert!(
            v.notas.iter().any(|n| n.contains("not confirmed")),
            "el gate declinado no puede callarse: {:?}",
            v.notas
        );

        // ESC en el gate: declinación INTENCIONADA — no es un error, no grita
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"3\n\nesc\nq\n"[..]));
        let mut v2 = VistaNotas { notas: vec![] };
        let _ = run_with(&mut io, &mut v2, &o);
        assert!(
            v2.notas.iter().all(|n| !n.contains("not confirmed")),
            "ESC es intención, no tropiezo: {:?}",
            v2.notas
        );

        // tecla sin papel en HOME y en LAUNCH (el «y y» del autor): aviso
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"y\n3\ny\nq\n"[..]));
        let mut v3 = VistaNotas { notas: vec![] };
        let _ = run_with(&mut io, &mut v3, &o);
        assert_eq!(
            v3.notas.iter().filter(|n| n.contains("invalid option")).count(),
            2,
            "{:?}",
            v3.notas
        );

        // Enter solo jamás es tropiezo: ningún aviso
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"\nq\n"[..]));
        let mut v4 = VistaNotas { notas: vec![] };
        let _ = run_with(&mut io, &mut v4, &o);
        assert!(v4.notas.is_empty(), "Enter en casa no es error: {:?}", v4.notas);
    }

    #[test]
    fn parse_sector_mb_y_numeros() {
        assert_eq!(parse_sector("100", 1000), Some(100));
        assert_eq!(parse_sector("3M", 100_000), Some(3 * SECTORS_PER_MB));
        assert_eq!(parse_sector("2m", 1000), Some(1000)); // saturado al total
        assert_eq!(parse_sector(" 5 ", 100), Some(5));
        assert_eq!(parse_sector("", 10), None);
        assert_eq!(parse_sector("x", 10), None);
    }

    #[test]
    fn render_map_prioridad_r_sobre_b_y_span_u() {
        let recs = vec![
            Record { sector: 0, flag: Flag::S, run: 1 },
            Record { sector: 10, flag: Flag::B, run: 2 },
            Record { sector: 11, flag: Flag::R, run: 1 },
            Record { sector: 99, flag: Flag::L, run: 1 },
            Record { sector: 20, flag: Flag::X, run: 1 },
            Record { sector: 10, flag: Flag::X, run: 1 },
            // Bandas: T/U/V se pintan y la peor gana; B/R mandan sobre ellas.
            Record { sector: 10, flag: Flag::T, run: 1 },
            Record { sector: 30, flag: Flag::T, run: 1 },
            Record { sector: 32, flag: Flag::T, run: 1 },
            Record { sector: 32, flag: Flag::V, run: 1 },
            Record { sector: 34, flag: Flag::V, run: 1 },
            Record { sector: 34, flag: Flag::X, run: 1 },
        ];
        let cells = render_map(0, 100, &recs);
        assert_eq!(cells.len(), MAP_CELLS);
        assert_eq!(cells[0], '\u{2588}'); // '█' avance
        assert_eq!(cells[10], 'B');
        assert_eq!(cells[11], 'R'); // R gana sobre B
        assert_eq!(cells[20], 'D'); // 'D' lento (flag X)
        assert_eq!(cells[10], 'B'); // B manda sobre un D intentado encima
        assert_eq!(cells[30], 'T'); // banda T1
        assert_eq!(cells[32], 'V'); // T3 gana sobre T1 en la misma celda
        assert_eq!(cells[34], 'D'); // X (T4) gana sobre V
        assert_eq!(cells[50], '\u{2588}');
        assert_eq!(cells[MAP_CELLS - 1], '\u{2591}'); // fuera del span: '░'
    }

    #[test]
    fn accion_mapa_a_runmode_identico_que_cli() {
        assert_eq!(mode_of_action(Action::Repair, None), Some(RunMode::Repair));
        assert_eq!(mode_of_action(Action::Scan, None), Some(RunMode::Scan));
        assert_eq!(mode_of_action(Action::Refresh, None), Some(RunMode::Refresh));
        assert_eq!(mode_of_action(Action::Regenerate, None), Some(RunMode::Regenerate));
        assert_eq!(mode_of_action(Action::Testwrite, None), Some(RunMode::TestWrite));
        // Reanudar hereda el modo del checkpoint
        let cp = Checkpoint {
            mode: RunMode::Refresh,
            start: 0,
            end: 10,
            last_sector: 1,
            stats: Default::default(),
            unit: 1,
        };
        assert_eq!(mode_of_action(Action::Reanudar, Some(&cp)), Some(RunMode::Refresh));
    }

    #[test]
    fn menu_escanea_y_panel_estadisticas() {
        let dir = temp_dir("scan");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 77);
        // 2 = solo escanear; Enter ejecutar; rango vacío ×2; 4 = estadísticas;
        // 1 = listar escaneados; 6 = volver; 0 = salir.
        let code = run_cursor(std::io::Cursor::new(b"2\n\n\n\n4\n1\n6\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let bytes = fs::read(o.log_dir.join("DISK77.LOG")).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("0=S1"));
        assert!(text.contains("15=L1"));
        assert!(o.log_dir.join("disklist.cfg").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// La ruta del menú comparte el cierre de la pasada con el CLI: absorbe la
    /// cola de registros que dejó un corte duro y la retira.
    #[test]
    fn menu_absorbe_la_cola_de_un_corte_duro() {
        let dir = temp_dir("journal");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 80);
        fs::create_dir_all(&o.log_dir).unwrap();
        fs::write(o.log_dir.join("DISK80.journal"), b"4=B2\r\n9=R1\r\n").unwrap();
        // 2 = escanear; Enter; rango por defecto; 0 = salir.
        let code = run_cursor(std::io::Cursor::new(b"2\n\n\n\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let t = fs::read_to_string(o.log_dir.join("DISK80.LOG")).unwrap();
        assert!(t.contains("4=B2"), "el menú perdió lo recuperado: {t}");
        assert!(t.contains("9=R1"), "se perdió el sector recuperado: {t}");
        assert!(
            !o.log_dir.join("DISK80.journal").exists(),
            "la cola sigue suelta después de volcada al .LOG"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn menu_regenerate_declinado_no_escribe() {
        let dir = temp_dir("regen");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 78);
        // 3 = regenerar rango (simple); n = declinar las advertencias; 0 = salir.
        let code = run_cursor(std::io::Cursor::new(b"3\nn\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        assert!(!o.log_dir.join("DISK78.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Refresco (grupo PASADAS 3) sobre medio sano: no escribe nada
    /// (ningún sector supera la banda T1) pero registra el par S/L.
    #[test]
    fn menu_refrescar_sanos_no_escribe() {
        let dir = temp_dir("refr");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 79);
        // 9 experto · 1 pasadas · 3 refrescar; Enter; rango vacío ×2; 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n1\n3\n\n\n\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        let t = fs::read_to_string(o.log_dir.join("DISK79.LOG")).unwrap();
        assert!(t.contains("0=S1") && t.contains("7=L1"), "log del refresco: {t}");
        assert!(!t.contains("=T1") && !t.contains("=X1"), "sin bandas: {t}");
        fs::remove_dir_all(&dir).ok();
    }

    /// Checkpoint de una pasada de ESCANEO cortada en 49): el menú lo detecta
    /// al abrir la unidad, ofrece reanudar al elegir ESCANEO, y la pasada
    /// continuada cierra el rango y fusiona los flags previos.
    #[test]
    fn menu_reanuda_desde_checkpoint() {
        use crate::engine::EngineStats;
        let dir = temp_dir("resume");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 100 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 42);
        fs::create_dir_all(&o.log_dir).unwrap();
        let cp = Checkpoint {
            mode: RunMode::Scan,
            start: 0,
            end: 100,
            last_sector: 49,
            stats: EngineStats {
                scanned: 50,
                ..Default::default()
            },
            unit: 42,
        };
        cp.save(&state_path(&o.log_dir, 42)).unwrap();
        fs::write(
            &o.log_dir.join("DISK42.LOG"),
            "0=S1\r\n10=B2\r\n\r\nDISK 42: 50 Kb in 100 sectors\r\nCreated=X",
        )
        .unwrap();
        // 2 = escanear; Enter ejecutar; línea vacía = aceptar la oferta
        // (default Y); luego estadísticas (4), listar (1), volver (6), salir (0).
        let code = run_cursor(std::io::Cursor::new(b"2\n\n\n4\n1\n6\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let t = fs::read_to_string(o.log_dir.join("DISK42.LOG")).unwrap();
        assert!(t.contains("0=S1"), "span histórico preservado: {t}");
        assert!(t.contains("10=B2"), "flags de la pasada cortada: {t}");
        assert!(t.contains("99=L1"), "la pasada reanudada cierra con L: {t}");
        assert!(!t.contains("50=S1"), "un solo borde S: {t}");
        // Pasada completa: el checkpoint ya no hace falta.
        assert!(!state_path(&o.log_dir, 42).exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Rechazada la oferta, el menú escanea desde cero y la rotación conserva
    /// el log parcial anterior en .001 (el checkpoint se reemplaza/borra).
    #[test]
    fn menu_declina_reanudar_y_rota_el_log_parcial() {
        use crate::engine::EngineStats;
        let dir = temp_dir("nore");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 100 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 43);
        fs::create_dir_all(&o.log_dir).unwrap();
        Checkpoint {
            mode: RunMode::Scan,
            start: 0,
            end: 100,
            last_sector: 49,
            stats: EngineStats {
                scanned: 50,
                ..Default::default()
            },
            unit: 43,
        }
        .save(&state_path(&o.log_dir, 43))
        .unwrap();
        fs::write(
            &o.log_dir.join("DISK43.LOG"),
            "0=S1\r\n10=B2\r\n\r\nDISK 43: 50 Kb in 100 sectors\r\nCreated=X",
        )
        .unwrap();
        // 2 = escanear; Enter; "n" = no reanudar; rango vacío ×2; 0 = salir.
        let code = run_cursor(std::io::Cursor::new(b"2\n\nn\n\n\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let t = fs::read_to_string(o.log_dir.join("DISK43.LOG")).unwrap();
        assert!(t.contains("0=S1") && t.contains("99=L1"), "pasada nueva: {t}");
        assert!(!t.contains("10=B2"), "sin merge: {t}");
        let t001 = fs::read_to_string(o.log_dir.join("DISK43.001")).unwrap();
        assert!(t001.contains("10=B2"), "el log cortado queda en .001: {t001}");
        assert!(!state_path(&o.log_dir, 43).exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Forense 1 (fs status, solo lectura): debe ejecutarse sobre el destino
    /// activo y devolver al menú sin romperlo.
    #[test]
    fn menu_capa_logica_devuelve_al_menu() {
        let dir = temp_dir("fscapa");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0u8; 16 * 512]).unwrap();
        let o = opts(img, &dir, 79);
        // 9 experto · 3 forense · 1 fs status sin mapa → el menú se repite → 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n3\n1\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        // fs status jamás escribe: ni logs ni checkpoints nuevos.
        assert!(!o.log_dir.join("DISK79.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    /// Battery en expert (MEDIO 3): sin la palabra ESCRIBIR no escribe nada.
    #[test]
    fn menu_battery_sin_palabra_no_escribe() {
        let dir = temp_dir("battery");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 76);
        // 9 experto · 5 medio · 3 battery; Enter ⇒ pide la palabra; "no" ⇒ no ejecuta; q sale.
        let code = run_cursor(std::io::Cursor::new(b"9\n5\n3\n\nno\nq\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512]);
        assert!(!o.log_dir.join("DISK76.LOG").exists());
        fs::remove_dir_all(&dir).ok();
    }

    // ---------- T11: el panel muestra los ajustes EFECTIVOS y su puerta ----------

    fn ctx_imagen(dir: &PathBuf, name: &str, sectors: usize) -> (PathBuf, Ctx) {
        let img = dir.join(name);
        fs::write(&img, vec![0xA5u8; sectors * 512]).unwrap();
        let ctx = Ctx {
            target: Objective::Image(img.clone()),
            total: sectors as u32,
            media: MediaKind::Unknown,
            dev_path: None,
            pending: None,
        };
        (img, ctx)
    }

    fn linea_de<'a>(lines: &'a [String], clave: &str) -> &'a str {
        lines
            .iter()
            .find(|l| l.contains(clave))
            .unwrap_or_else(|| panic!("el panel no tiene la fila {clave}: {lines:#?}"))
            .as_str()
    }

    #[test]
    fn panel_de_lanzamiento_con_los_ajustes_efectivos_del_motor() {
        let dir = temp_dir("panel_scan");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 77);
        let state = AppState::nuevo(vec![], vec![]);
        let v = launch_lines(&state, &ctx, &o, Action::Scan, None);
        assert!(v.iter().any(|l| l.contains("IS actually applied")));
        // cada ajuste del motor aparece con su valor y su motivo
        for clave in [
            textos::t("opt_bulk"),
            textos::t("opt_prefetch"),
            textos::t("opt_jobs"),
            textos::t("opt_durability"),
            textos::t("opt_verify"),
            textos::t("opt_compare"),
            textos::t("opt_prescan"),
        ] {
            let l = linea_de(&v, &clave);
            assert!(!l.trim().is_empty());
        }
        // jobs apagado en imagen (medio sin confirmar) ⇒ marcado y con motivo
        let j = linea_de(&v, &textos::t("opt_jobs"));
        assert!(j.starts_with('✗'), "puerta apagada marcada: {j}");
        assert!(j.contains("NOT DETECTED"), "el panel dice por qué: {j}");
        // scan: la verificación y la comparación tampoco aplican
        assert!(linea_de(&v, &textos::t("opt_verify")).starts_with('✗'));
        assert!(linea_de(&v, &textos::t("opt_compare")).starts_with('✗'));
        // prescan ON en scan
        let p = linea_de(&v, &textos::t("opt_prescan"));
        assert!(p.starts_with(' '), "ajuste activo sin marca: {p}");
        assert!(p.contains("ON"), "{p}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn panel_de_lanzamiento_decla_su_puerta_o_sus_advertencias() {
        let dir = temp_dir("panel_gate");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 78);
        let state = AppState::nuevo(vec![], vec![]);

        // battery: el panel dice qué palabra hay que teclear
        let v = launch_lines(&state, &ctx, &o, Action::Testwrite, None);
        let txt = v.join("\n");
        assert!(txt.contains("ESCRIBIR"), "la puerta † se anuncia: {txt}");
        // regenerar: advertencias del original, y NO una palabra que teclear
        let v = launch_lines(&state, &ctx, &o, Action::Regenerate, None);
        let txt = v.join("\n");
        assert!(txt.contains("Regenerating every sector"), "{txt}");
        assert!(!txt.contains('†'), "regen-rango no tiene palabra: {txt}");
        assert!(!txt.contains("ESCRIBIR"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn menu_battery_palabra_erronea_no_ejecuta() {
        // paridad con la CLI: escribir MAL la palabra ⇒ la acción no se ejecuta
        let dir = temp_dir("battery_err");
        let img = dir.join("img.raw");
        fs::write(&img, vec![0xA5u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 79);
        // experto · medio · battery · Enter (ejecutar) · palabra mal · salir
        let code = run_cursor(std::io::Cursor::new(b"9\n5\n3\n\nESCRIBIRR\nq\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 8 * 512], "la battery no tocó el medio");
        assert!(!o.log_dir.join("DISK79.LOG").exists(), "sin pasada no hay log");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn key_from_line_tabla() {
        assert_eq!(key_from_line(""), Key::Enter);
        assert_eq!(key_from_line(" 4 "), Key::Num(4));
        assert_eq!(key_from_line("0"), Key::Num(0));
        assert_eq!(key_from_line("F"), Key::Char('f'));
        assert_eq!(key_from_line("xyz"), Key::Char('x'));
        assert_eq!(key_from_line("esc"), Key::Esc);
    }

    #[test]
    fn filas_de_pantalla_contienen_sus_claves() {        // el renderer vivo pinta estas mismas filas: si una cambia de sitio,
        // este test lo detecta (títulos canónicos del flujo)
        assert_eq!(home_simple_lines()[0], "SIMPLE MENU");
        assert_eq!(home_expert_lines()[0], "EXPERT MENU");
        assert_eq!(group_lines(Group::Pasadas)[0], "GROUP · PASSES");
        assert_eq!(group_lines(Group::Medio)[3], " 3. Multipattern battery († WRITE: writes 00/AA/55/FF and restores)");
        let state = AppState::nuevo(vec![], vec![]);
        assert!(objetivo_lines(&state)[0].starts_with("OBJECTIVE SELECTION"));
        assert!(reanudar_lines(&state)[0].starts_with("RESUME"));
        assert!(ajuste_lines(&state, false)[0].starts_with("PASS SETTING"));
    }

    #[test]
    fn el_panel_de_ajuste_muestra_cada_campo_con_su_puerta_real() {
        let mut state = AppState::nuevo(vec![], vec![]);
        let sin_solido = ajuste_lines(&state, false);
        // jobs: inhabilitado CON MOTIVO cuando no hay sólido detectado (RF-5)
        let jobs = sin_solido.iter().find(|l| l.contains("jobs")).expect("fila jobs");
        assert!(jobs.contains("solid state not detected"), "{jobs}");
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("bulk") && l.contains("128/256/512/1024")));
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("fsync→mapfile ALWAYS") && l.contains("durability")));
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("verification") && l.contains("compares after rewriting")));
        assert!(sin_solido.iter().any(|l| l.contains("rescue/clone only")));
        assert!(sin_solido.iter().any(|l| l.contains("empty = full map")));
        assert!(sin_solido
            .iter()
            .any(|l| l.contains("CANNOT offer what the CLI would reject")));
        // con sólido detectado, la fila jobs deja de hablar de rechazo
        let con_solido = ajuste_lines(&state, true);
        let jobs = con_solido.iter().find(|l| l.contains("jobs")).expect("fila jobs");
        assert!(!jobs.contains("not detected"), "{jobs}");
        // lo declarado se ve en su fila
        state.ajuste.bulk = 256;
        state.ajuste.bloque = 512;
        state.ajuste.reintentos = 2;
        state.ajuste.ventana = Some((10, 100));
        let v = ajuste_lines(&state, true);
        assert!(v.iter().any(|l| l.contains("[256]")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("block [512]") && l.contains("retries [2]")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("10..100")), "{v:#?}");
    }

    #[test]
    fn la_edicion_del_panel_aplica_lo_que_la_cli_acepta_y_rechaza_lo_demás() {
        let mut st = AppState::nuevo(vec![], vec![]);
        // 1 bulk: solo la lista del motor
        assert!(ajuste_edit(&mut st, "1", &["384"], false, 100).is_err());
        assert_eq!(st.ajuste.bulk, 1024, "un rechazo no cambia nada");
        assert!(ajuste_edit(&mut st, "1", &["256"], false, 100).is_ok());
        assert_eq!(st.ajuste.bulk, 256);
        assert!(ajuste_edit(&mut st, "1", &["veintiséis"], false, 100).is_err());
        // 2 prefetch on/off
        assert!(ajuste_edit(&mut st, "2", &["off"], false, 100).is_ok());
        assert!(!st.ajuste.prefetch);
        // 3 jobs: sin sólido, err CON motivo visible (como el error CLI)
        let e = ajuste_edit(&mut st, "3", &["4"], false, 100).unwrap_err();
        assert!(e.contains("solid"), "{e}");
        assert_eq!(st.ajuste.jobs, None);
        assert!(ajuste_edit(&mut st, "3", &["9"], true, 100).is_ok());
        assert_eq!(st.ajuste.jobs, Some(crate::engine::MAX_JOBS));
        // 4 sync: los niveles de --sync; auto = None
        assert!(ajuste_edit(&mut st, "4", &["checkpoint"], false, 100).is_ok());
        assert_eq!(st.ajuste.sync, Some(crate::engine::SyncLevel::Checkpoint));
        assert!(ajuste_edit(&mut st, "4", &["auto"], false, 100).is_ok());
        assert_eq!(st.ajuste.sync, None);
        assert!(ajuste_edit(&mut st, "4", &["cuando-quieran-los-ángeles"], false, 100).is_err());
        // 5 compare auto/on/off
        assert!(ajuste_edit(&mut st, "5", &["on"], false, 100).is_ok());
        assert_eq!(st.ajuste.compare, Some(true));
        assert!(ajuste_edit(&mut st, "5", &["auto"], false, 100).is_ok());
        assert_eq!(st.ajuste.compare, None);
        // 6 bloque + reintentos (topes CLI aplicados, no inventados)
        assert!(ajuste_edit(&mut st, "6", &["256", "2"], false, 100).is_ok());
        assert_eq!((st.ajuste.bloque, st.ajuste.reintentos), (256, 2));
        assert!(ajuste_edit(&mut st, "6", &["256"], false, 100).is_err(), "faltan valores");
        // 7 ventana validada contra el mapa
        assert!(ajuste_edit(&mut st, "7", &["10", "150"], false, 100).is_err(), "no puede ser mayor que el mapa");
        assert_eq!(st.ajuste.ventana, None);
        assert!(ajuste_edit(&mut st, "7", &["10", "100"], false, 100).is_ok());
        assert_eq!(st.ajuste.ventana, Some((10, 100)));
        assert!(ajuste_edit(&mut st, "7", &[], false, 100).is_ok(), "vacío = mapa completo");
        assert_eq!(st.ajuste.ventana, None);
        // campo que no existe en el panel
        assert!(ajuste_edit(&mut st, "9", &["1"], false, 100).is_err());
    }

    #[test]
    fn el_subpanel_de_ajuste_lista_las_opciones_cerradas_con_su_puerta() {
        // T29 (RF-5, aclaración 2026-12-03): los valores cerrados se eligen en
        // un menú de opciones; la puerta (jobs sin sólido) no ofrece valores.
        assert_eq!(ajuste_opciones(1, false), vec!["128", "256", "512", "1024"]);
        assert_eq!(ajuste_opciones(2, true), vec!["on", "off"]);
        assert_eq!(ajuste_opciones(3, false), Vec::<String>::new(), "puerta: nada que ofrecer");
        assert_eq!(ajuste_opciones(3, true), vec!["1", "2", "3", "4"]);
        assert_eq!(ajuste_opciones(4, false), vec!["auto", "off", "checkpoint", "every", "sector"]);
        assert_eq!(ajuste_opciones(5, false), vec!["auto", "on", "off"]);
        assert!(ajuste_opciones(6, false).is_empty(), "valor libre: entrada inline");
        assert!(ajuste_opciones(7, false).is_empty(), "valor libre: entrada inline");
        // número o nombre del panel → mismo campo; lo demás no es campo
        assert_eq!(ajuste_campo_numero("3"), Some(3));
        assert_eq!(ajuste_campo_numero("Bulk"), Some(1));
        assert_eq!(ajuste_campo_numero("ventana"), Some(7));
        assert_eq!(ajuste_campo_numero("256"), None);
        assert_eq!(ajuste_campo_numero("9"), None);
    }

    #[test]
    fn las_filas_del_subpanel_resaltan_el_actual_y_la_puerta() {
        let mut st = AppState::nuevo(vec![], vec![]);
        ajuste_edit(&mut st, "1", &["256"], false, 100).unwrap();
        let v = ajuste_campo_lines(&st, 1, false, 100);
        assert!(v.iter().any(|l| l.contains("128")), "{v:#?}");
        assert!(v.iter().any(|l| l.contains("▶256")), "{v:#?}");
        let door = ajuste_campo_lines(&st, 3, false, 100);
        assert!(door.iter().any(|l| l.contains("solid")), "la puerta con su motivo: {door:#?}");
        assert!(!door.iter().any(|l| l.contains(" 1. 1")), "no ofrecer lo que la CLI rechazaría");
        let libre = ajuste_campo_lines(&st, 7, false, 100);
        assert!(libre.iter().any(|l| l.contains("0")), "ventana: 0 = mapa completo: {libre:#?}");
    }

    #[test]
    fn los_nombres_del_panel_editan_igual_que_sus_numeros() {
        // campo A3 (2026-12-03): la intuición del operador es escribir el
        // nombre, no el número (la pista del panel ya muestra ambos). Los
        // nombres aceptan los MISMOS valores y validaciones que los números.
        let mut st = AppState::nuevo(vec![], vec![]);
        assert!(ajuste_edit(&mut st, "bulk", &["256"], false, 100).is_ok());
        assert_eq!(st.ajuste.bulk, 256);
        assert!(ajuste_edit(&mut st, "PREFETCH", &["off"], false, 100).is_ok());
        assert!(!st.ajuste.prefetch);
        // el nombre conserva el rechazo con motivo visible
        let e = ajuste_edit(&mut st, "jobs", &["4"], false, 100).unwrap_err();
        assert!(e.contains("solid"), "{e}");
        assert!(ajuste_edit(&mut st, "durability", &["checkpoint"], false, 100).is_ok());
        assert_eq!(st.ajuste.sync, Some(crate::engine::SyncLevel::Checkpoint));
        assert!(ajuste_edit(&mut st, "verify", &["on"], false, 100).is_ok());
        assert_eq!(st.ajuste.compare, Some(true));
        assert!(ajuste_edit(&mut st, "block", &["512", "2"], false, 100).is_ok());
        assert_eq!((st.ajuste.bloque, st.ajuste.reintentos), (512, 2));
        assert!(ajuste_edit(&mut st, "window", &["10", "100"], false, 100).is_ok());
        assert_eq!(st.ajuste.ventana, Some((10, 100)));
        // un nombre que no existe en el panel avisa igual que un número falso
        assert!(ajuste_edit(&mut st, "cache", &["1"], false, 100).is_err());
    }

    #[test]
    fn el_ajuste_editado_se_materializa_en_las_opciones_que_ve_el_motor() {
        // launch construye CommonOpts vía opts_efectivos: todo lo declarado
        // en el panel debe aparecer tal cual en las opciones del pipeline.
        let dir = temp_dir("ajuste_mat");
        let o = opts(dir.join("img.raw"), &dir, 77);
        let aj = super::super::app::Ajuste {
            bulk: 256,
            prefetch: false,
            jobs: Some(2),
            sync: Some(crate::engine::SyncLevel::Off),
            compare: Some(true),
            bloque: 512,
            reintentos: 2,
            ventana: Some((8, 16)),
        };
        let v = opts_efectivos(&o, &aj, None);
        assert_eq!(v.bulk, Some(256));
        assert!(v.no_prefetch);
        assert_eq!(v.jobs, Some(2));
        assert_eq!(v.sync, Some(crate::engine::SyncLevel::Off));
        assert_eq!(v.compare, Some(true));
        assert_eq!(v.block, 512);
        assert_eq!(v.retries, 2);
        assert_eq!(v.start, 8);
        assert_eq!(v.end, Some(16));
        // sin edición (ajuste sembrado con defaults): idéntico a la CLI muda
        let d = opts_efectivos(&o, &super::super::app::Ajuste::default(), None);
        assert_eq!(d.bulk, Some(1024));
        assert!(!d.no_prefetch);
        assert_eq!(d.jobs, None);
        assert_eq!(d.sync, None);
        assert_eq!(d.compare, None);
        assert_eq!(d.block, 128);
        assert_eq!(d.retries, 3);
        assert_eq!(d.start, 0);
        assert_eq!(d.end, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lo_que_el_panel_de_ajuste_declara_es_lo_que_el_motor_recibe() {
        // «Lo que ves es lo que se aplica» no puede quedarse en el cartel:
        // una ventana editada EN EL PANEL (no por CLI) tiene que recortar la
        // pasada. El log del motor es la prueba: su `L` cae en el último
        // sector del tramo declarado, no al final del disco.
        let dir = temp_dir("ajuste_motor");
        let img = dir.join("a.img");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 79);
        // 9 experto · 6 ajuste · «7 4 8» ventana 4..8 · Esc aplicar y volver ·
        // 1 grupo pasadas · 1 solo escanear · Enter ejecutar (el rango ya está
        // fijado por el panel: no se pregunta) · cierre · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n6\n7 4 8\nesc\n1\n1\n\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        let log = fs::read_to_string(o.log_dir.join("DISK79.LOG")).expect("el motor escribió su log");
        assert!(log.contains("\n7=L1\n") || log.contains("\r\n7=L1\r\n"), "{log}");
        assert!(!log.contains("15=L1"), "el barrido llegó al final del disco: {log}");
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 16 * 512], "scan jamás escribe");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- islotes (pantalla M17) ------------------------------------------------

    /// Mapa deislotes de prueba: tres islotes separados por terreno sano
    /// (100 pendientes machacados, 50 agotados, 10 agotados).
    fn mapa_de_islotes(dir: &PathBuf, nombre: &str) -> PathBuf {
        let mut m = crate::mapfile::MapFile::new(1000);
        m.set(0, 100, crate::mapfile::MapStatus::Scraped, 4);
        m.set(400, 50, crate::mapfile::MapStatus::Failed, 0);
        m.set(900, 10, crate::mapfile::MapStatus::Scraped, 2);
        m.set(100, 300, crate::mapfile::MapStatus::Good, 0);
        m.set(450, 450, crate::mapfile::MapStatus::Good, 0);
        m.set(910, 90, crate::mapfile::MapStatus::Good, 0);
        let p = dir.join(nombre);
        m.save(&p).unwrap();
        p
    }

    #[test]
    fn la_lista_de_islotes_pinta_rango_tamaño_y_situación_por_tamaño() {
        let dir = temp_dir("islotes");
        let mp = mapa_de_islotes(&dir, "i.map");
        let m = crate::mapfile::MapFile::load(&mp).unwrap();
        let islas = m.islands();
        let mut st = AppState::nuevo(vec![], vec![]);
        st.islotes = islas
            .iter()
            .map(|i| super::super::app::Islote {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        st.marcados = vec![1];
        let v = islotes_lines(&st, &islas);
        assert!(v[0].contains("3 islets"), "{v:#?}");
        // T47: con más de un islote, la nota de fusión va bajo el título.
        assert!(v[1].contains("fuse adjacent"), "nota de fusión: {}", v[1]);
        // orden por tamaño decreciente: 100, 50, 10
        assert!(
            v[2].starts_with(" □ 1.") && v[2].contains("0..100") && v[2].contains("100 sectors"),
            "fila 1: {}",
            v[2]
        );
        assert!(v[3].contains('■') && v[3].contains("400..450"), "marcado en ■: {}", v[3]);
        assert!(v[3].contains("MiB") && v[4].contains("MiB"), "{v:#?}");
        // situación desde los datos del propio islote, jamás inventada
        assert!(v[2].contains("unreadables exhausted") && v[2].contains("retries 4"), "fila 1: {}", v[2]);
        assert!(v[3].contains("pending"), "fila 2: {}", v[3]);
        assert!(v[4].contains("exhausted"), "fila 3: {}", v[4]);
        assert!(v.iter().any(|l| l.contains("master map is NOT edited")), "{v:#?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn una_fila_de_islote_cabe_en_el_frame_y_no_se_parte_en_dos() {
        // Números enormes (dominio de cientos de GB) y la situación más larga:
        // la fila sigue dentro del ancho útil del frame (75) porque una fila
        // partida en dos desplazaría las siguientes y rompería click≡tecla. Lo
        // que se acorta es la situación, jamás el nº, el rango ni el tamaño.
        let mut st = AppState::nuevo(vec![], vec![]);
        let islas = vec![
            crate::mapfile::Island {
                start: 939_860_792,
                len: 12_664,
                failed: 7_850,
                scraped: 4_814,
                retries_max: 255,
            },
            crate::mapfile::Island {
                start: 111_588,
                len: 5,
                failed: 5,
                scraped: 0,
                retries_max: 255,
            },
        ];
        let v = islotes_lines(&st, &islas);
        for l in &v[1..=3] {
            // la nota de fusión también tiene que caber entera
            assert!(l.chars().count() <= 75, "fila de {} columnas: {}", l.chars().count(), l);
        }
        assert!(v[2].contains("939860792..939873456") && v[2].contains("12664 sectors"), "{}", v[2]);
        assert!(v[2].contains("MiB") && v[2].contains("pend"), "{}", v[2]);
        assert!(v[3].contains("hammered") && v[3].contains("retries 255"), "{}", v[3]);
    }

    #[test]
    fn el_mapfile_de_la_pasada_se_hereda_si_existe() {
        // T34 (campo A5): tras el cierre con pendientes ISLOTES pedía «point it
        // with --map» aunque la pasada acababa de escribir su mapfile al lado
        // de la imagen. Se hereda el que EXISTE; jamás se inventa uno.
        let dir = temp_dir("hereda-mapa");
        let img = dir.join("fase3.img");
        fs::write(&img, vec![0u8; 512]).unwrap();
        assert_eq!(
            mapa_heredado(&Objective::Image(img.clone())),
            None,
            "sin sidecar no hay nada que heredar"
        );
        let mapa = dir.join("fase3.img.map");
        fs::write(&mapa, b"x").unwrap();
        assert_eq!(
            mapa_heredado(&Objective::Image(img.clone())),
            Some(mapa.clone()),
            "la convención del rescate es <imagen-destino>.map"
        );
        fs::remove_file(&mapa).unwrap();
        let copia = dir.join("fase3.img.clone.map");
        fs::write(&copia, b"x").unwrap();
        assert_eq!(
            mapa_heredado(&Objective::Image(img.clone())),
            Some(copia),
            "la copia deja <imagen>.clone.map"
        );
        assert_eq!(
            mapa_heredado(&Objective::Raw(PathBuf::from("/dev/rdisk9"))),
            None,
            "un disco crudo no tiene convención de nombre: nada que heredar"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Campo D (2026-12-04, con el mapa real de 972 islotes): teclear «4000»
    /// en ISLOTES no marcaba nada y la pantalla NO decía por qué — la máquina
    /// avisaba (aviso_bad) pero esta pantalla no consumía el aviso. Rojo aquí.
    #[test]
    fn un_numero_fuera_de_lista_en_islotes_lo_dice_y_no_mueve_la_pagina() {
        struct VistaFrame {
            frames: Vec<Vec<String>>,
        }
        impl View for VistaFrame {
            fn show_screen(&mut self, _t: &str, l: &[String]) {
                self.frames.push(l.to_vec());
            }
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
            fn nota(&mut self, text: &str) {
                if let Some(ult) = self.frames.last_mut() {
                    ult.push(text.to_string());
                }
            }
        }
        let dir = temp_dir("islotes-fuera");
        let image = dir.join("img.raw");
        fs::write(&image, vec![0u8; 512]).unwrap();
        let mut o = opts(image.clone(), &dir, 1);
        o.map_path = Some(mapa_de_islotes(&dir, "i.map")); // 3 islotes
        // simple → experto → ISLOTES; marcar el 2; teclear 4000; salir
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"9\n7\n2\n4000\nq\n"[..]));
        let mut v = VistaFrame { frames: vec![] };
        assert_eq!(run_with(&mut io, &mut v, &o), ExitCode::SUCCESS);
        let isl = v
            .frames
            .iter()
            .filter(|f| f.iter().any(|l| l.contains("islets sorted by size")))
            .collect::<Vec<_>>();
        assert!(isl.len() >= 2, "ISLOTES tenía que pintarse antes y después: {:?}", isl);
        let antes = &isl[isl.len() - 2];
        let despues = isl[isl.len() - 1];
        assert!(
            antes.iter().any(|l| l.contains("\u{25a0} 2.")),
            "el 2 estaba marcado antes del tropiezo: {:?}",
            antes
        );
        assert!(
            despues.iter().any(|l| l.contains("no islet 4000")),
            "el tropiezo no puede ser silencioso: {:?}",
            despues
        );
        assert!(
            despues.iter().any(|l| l.contains("\u{25a0} 2.")),
            "un número inexistente no cambia la lista: {:?}",
            despues
        );
        assert!(
            !despues.iter().any(|l| l.contains("\u{25a0} 4000")),
            "jamás se marca fuera de la lista: {:?}",
            despues
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Campo D: «q» sale desde TODAS las pantallas (flujo §4) y la barra del
    /// objetivo lo promete en ISLOTES («[q]uit»). ISLOTES descartaba la
    /// transición: repintaba la lista y volvía a esperar otra tecla.
    #[test]
    fn q_desde_islotes_sale_a_la_primera_sin_repintar() {
        struct VistaCuenta {
            isletes: usize,
        }
        impl View for VistaCuenta {
            fn show_screen(&mut self, t: &str, _l: &[String]) {
                if t == textos::t("scr_islotes") {
                    self.isletes += 1;
                }
            }
            fn with_plain(&mut self, f: &mut dyn FnMut(&mut dyn View)) {
                f(self)
            }
        }
        let dir = temp_dir("islotes-qt");
        let image = dir.join("img.raw");
        fs::write(&image, vec![0u8; 512]).unwrap();
        let mut o = opts(image.clone(), &dir, 1);
        o.map_path = Some(mapa_de_islotes(&dir, "i.map"));
        // simple → experto → ISLOTES → «q». Sin más teclas: si «q» se descarta,
        // la lista se repinta y el menú se queda pidiendo otra.
        let mut io = TextIO::from_cursor(std::io::Cursor::new(&b"9\n7\nq\n"[..]));
        let mut v = VistaCuenta { isletes: 0 };
        assert_eq!(run_with(&mut io, &mut v, &o), ExitCode::SUCCESS);
        assert_eq!(v.isletes, 1, "ISLOTES se pinta una sola vez: {:?}", v.isletes);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sin_mapfile_islotes_dice_lo_que_hay_en_lugar_de_pedir_a_ciegas() {
        // T34: el aviso tiene que reflejar lo que la pasada dejó, no una frase
        // fija. Sin daño registrado la palabra honesta; con daño, dónde vive.
        let mut st = AppState::nuevo(vec![], vec![]);
        st.danos_registrados = Some(false);
        let v = islotes_sin_mapfile(&st);
        assert!(
            v.iter().any(|l| l.contains("no damage recorded")),
            "cierre limpio: {:?} {:?}",
            v[1],
            v.get(2)
        );
        st.danos_registrados = Some(true);
        let v = islotes_sin_mapfile(&st);
        assert!(v.iter().any(|l| l.contains("--map")), "{:#?}", v);
        assert!(
            !v.iter().any(|l| l.contains("no damage recorded")),
            "con daño registrado no se puede afirmar que no lo hay: {}",
            v[1]
        );
        st.danos_registrados = None;
        let v = islotes_sin_mapfile(&st);
        assert!(v.iter().any(|l| l.contains("--map")), "{:#?}", v);
    }

    #[test]
    fn un_numero_largo_en_la_linea_es_numero_no_una_letra() {
        // T43: con 941 islotes «300» no puede degradarse a Char('3') — el
        // techo u8 del número dejaba fuera de alcance media lista incluso en
        // el renderer plano, que sí lee la línea entera.
        assert_eq!(key_from_line("300"), Key::Num(300));
        assert_eq!(key_from_line("941"), Key::Num(941));
        assert_eq!(key_from_line(" 4 "), Key::Num(4));
    }

    #[test]
    fn la_lista_de_islotes_se_pagina_sin_perder_la_paridad_de_la_fila() {
        // T43 (campo C: «no hay scroll y el número es de un dígito»): la
        // lista ofrece páginas y la fila n sigue siendo la fila n, con su
        // número completo impreso (click≡tecla sobre 141..160 sigue valiendo).
        let mut st = AppState::nuevo(vec![], vec![]);
        let islas: Vec<crate::mapfile::Island> = (0..941u64)
            .map(|i| crate::mapfile::Island {
                start: i * 10,
                len: 3,
                failed: 1,
                scraped: 2,
                retries_max: 3,
            })
            .collect();
        st.islotes = islas
            .iter()
            .map(|i| super::super::app::Islote {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        st.ajustar_islotes(20);
        st.islotes_pagina = 7;
        let v = islotes_lines(&st, &islas);
        // título + nota de fusión (T47) + 20 filas + paginador + nota del maestro
        assert_eq!(v.len(), 24, "{:#?}", v);
        assert!(
            v[2].starts_with(" □ 141.") && v[2].contains("1400..1403"),
            "primera fila de la página: {}",
            v[2]
        );
        assert!(v[21].starts_with(" □ 160."), "última fila de la página: {}", v[21]);
        for l in &v[2..=21] {
            assert!(l.chars().count() <= 75, "fila partida rompería el click: {}", l);
        }
        assert!(
            v[22].contains("rows 141-160 of 941") && v[22].contains("[n]") && v[22].contains("[p]"),
            "paginador honesto: {}",
            v[22]
        );
        assert!(v[23].contains("master map is NOT edited"), "{}", v[23]);
    }

    #[test]
    fn sin_paginacion_la_lista_de_islotes_sale_entera_sin_teclas_de_pagina() {
        // El plano no tiene altura que respetar: imprime la lista completa y
        // no promete teclas de página que no puede cumplir.
        let mut st = AppState::nuevo(vec![], vec![]);
        let islas: Vec<crate::mapfile::Island> = (0..941u64)
            .map(|i| crate::mapfile::Island {
                start: i * 10,
                len: 3,
                failed: 1,
                scraped: 2,
                retries_max: 3,
            })
            .collect();
        st.islotes = islas
            .iter()
            .map(|i| super::super::app::Islote {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        let v = islotes_lines(&st, &islas);
        assert_eq!(v.len(), 944, "título + nota de fusión + 941 filas + nota del maestro");
        assert!(!v.iter().any(|l| l.contains("[n]")), "{:#?}", v[1]);
        assert!(v[942].starts_with(" □ 941."), "la última fila sigue ahí: {}", v[942]);
    }

    #[test]
    fn las_etiquetas_del_menu_no_prometen_lo_que_no_es() {
        // T37: «llega con la interfaz viva» mentía en el `-std`: MAPAS y
        // MEDIO también se recorren en el menú plano.
        for key in ["menu_e4", "menu_e5"] {
            assert!(
                !textos::text_for(textos::Lang::En, key).contains("live interface"),
                "{key}"
            );
            assert!(
                !textos::text_for(textos::Lang::Es, key).contains("interfaz viva"),
                "{key}"
            );
        }
    }

    #[test]
    fn los_subpaneles_de_valor_libre_no_repiten_su_pregunta() {
        // T38: el frame de los subpaneles SIN opciones cerradas incluía la
        // pregunta y el ask libre la imprimía otra vez: fila duplicada.
        let st = AppState::nuevo(vec![], vec![]);
        for campo in [6u8, 7u8] {
            let v = ajuste_campo_lines(&st, campo, false, 1000);
            assert!(
                !v.iter().any(|l| *l == textos::t("adj_campo_q")),
                "campo {campo}: la pregunta la estrena el ask: {v:?}"
            );
        }
        // Con opciones numeradas no hay ask libre: ahí la guía del frame se queda.
        let v = ajuste_campo_lines(&st, 1, false, 1000);
        assert!(
            v.iter().any(|l| *l == textos::t("adj_campo_q")),
            "con opciones la guía sigue en el frame: {v:?}"
        );
    }

    // ---- pasada-ventana derivada de los islotes ------------------------------

    /// AppState sobre el mapa de prueba (3 islotes: 0..100 agotado, 400..450
    /// pendiente, 900..910 agotado) con sus islotes ya listados como en la
    /// pantalla.
    fn state_con_islotes(mapa: &crate::mapfile::MapFile) -> AppState {
        let mut st = AppState::nuevo(vec![], vec![]);
        st.islotes = mapa
            .islands()
            .iter()
            .map(|i| super::super::app::Islote {
                start: i.start,
                end: i.start + i.len,
            })
            .collect();
        st
    }

    #[test]
    fn el_artefacto_de_ventana_sigue_el_idioma_de_la_interfaz() {
        // T44: con la UI inglesa el artefacto salía con nombre español.
        assert_eq!(sufijo_ventana(textos::Lang::En), ".window.map");
        assert_eq!(sufijo_ventana(textos::Lang::Es), ".ventana.map");
    }

    #[test]
    fn cambiar_rango_desde_la_pausa_pregunta_con_el_cursor_como_default() {
        // T33: tras «cambiar rango (keeps checkpoint)» el rango se pregunta
        // DIRECTO: vacío = retomar donde quedó la pasada; teclear = cambiarlo.
        let dir = temp_dir("replanrango");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 8 * 512]).unwrap();
        let o = opts(img.clone(), &dir, 24);
        let plan = crate::state::ResumePlan { start: 500, end: 1000, done: 400 };
        // Vacío preserva el cursor exacto donde la pasada lo dejó.
        let mut io = ScriptIO::new(vec!["", ""]);
        assert_eq!(
            rango_de_lanzamiento(&mut io, None, Some(&plan), &o, 1000, true),
            Some((500, 1000))
        );
        // Teclear cambia el rango con la misma pregunta.
        let mut io = ScriptIO::new(vec!["600", "900"]);
        assert_eq!(
            rango_de_lanzamiento(&mut io, None, Some(&plan), &o, 1000, true),
            Some((600, 900))
        );
        // Sin la promesa, reanudar sigue siendo silencioso: no consume teclas.
        let io_vacio: Vec<String> = Vec::new();
        let mut io = ScriptIO::new(io_vacio);
        assert_eq!(
            rango_de_lanzamiento(&mut io, None, Some(&plan), &o, 1000, false),
            Some((500, 1000))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_tecla_esc_fisica_es_retroceso_no_valor() {
        // T39: la tecla física llega a un prompt plano como byte \x1b suelto.
        // Los prompts prometen «esc»: si el byte se toma por valor se fabrican
        // rutas fantasma (el export de MAPAS crearía un fichero llamado $'\x1b').
        assert!(es_retroceso("esc") && es_retroceso("ESC") && es_retroceso("\u{1b}"));
        assert!(!es_retroceso("0") && !es_retroceso("escucha") && !es_retroceso("/tmp/x"));

        // ask_sector: ESC física cancela; vacío acepta el default (no es «mal valor»).
        let dir = temp_dir("escsector");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 8 * 512]).unwrap();
        let mut o = opts(img.clone(), &dir, 23);
        let _ = &mut o;
        let mut io = ScriptIO::new(vec!["\u{1b}"]);
        assert_eq!(ask_sector(&mut io, "q", 5, 8), None, "ESC cancela la pregunta");
        let mut io = ScriptIO::new(vec![""]);
        assert_eq!(ask_sector(&mut io, "q", 5, 8), Some(5), "vacío es el default");

        // Flujo completo: experto → MAPAS → Export; ESC física en la pregunta
        // de salida declina honesto y el menú sale limpio sin crear el fantasma.
        let mp = dir.join("i.map");
        crate::mapfile::MapFile::new(8).save(&mp).unwrap();
        o.map_path = Some(mp);
        let mut io = ScriptIO::new(vec!["9", "4", "3", "\u{1b}", "\u{1b}", "0"]);
        assert_eq!(run_with(&mut io, &mut TextRenderer, &o), ExitCode::SUCCESS);
        assert!(!Path::new("\u{1b}").exists(), "nadie debió crear un fichero $'\\x1b'");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_ventana_derivada_cubre_los_islotes_marcados_y_nombra_su_artefacto() {
        let dir = temp_dir("ventanaderivada");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        // Nada marcado: no hay ventana que lanzar, y eso se dice con su palabra.
        let e = ventana_derivada(&st, &mp, &mapa).unwrap_err();
        assert!(e.contains("mark"), "{e}");

        // Un islote marcado (el 2º de la lista: 400..450) ⇒ ventana exacta.
        st.marcados = vec![1];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        assert_eq!((v.start, v.end, v.sectores, v.marcados), (400, 450, 50, 1), "{v:?}");
        assert_eq!(v.tramos, 1, "{v:?}");
        assert_eq!(
            v.artefacto,
            dir.join("fase3.map.window.map"),
            "el artefacto se deriva del nombre del maestro"
        );

        // Dos islotes marcados ⇒ la ventana es su envolvente, con el terreno
        // sano de en medio dentro: lo sano se declara, no se barre.
        st.marcados = vec![1, 2];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        assert_eq!((v.start, v.end, v.sectores, v.marcados), (400, 910, 510, 2), "{v:?}");
        assert_eq!(v.tramos, 2, "la pasada visita solo los tramos pendientes: {v:?}");

        // Coordenadas por encima de lo que esta versión maneja: rechazo honesto.
        let mut st_grande = AppState::nuevo(vec![], vec![]);
        st_grande.islotes = vec![super::super::app::Islote {
            start: 4_294_967_200,
            end: 4_294_967_300,
        }];
        st_grande.marcados = vec![0];
        let mapa_grande = crate::mapfile::MapFile::new(4_294_967_300);
        let e = ventana_derivada(&st_grande, &mp, &mapa_grande).unwrap_err();
        assert!(e.contains("2 TiB"), "{e}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_artefacto_derivado_es_texto_golden_recortado_y_deja_el_maestro_intacto() {
        let dir = temp_dir("artefacto");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let antes = fs::read(&mp).unwrap();
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marcados = vec![1];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        escribir_artefacto_ventana(&mapa, &v).unwrap();

        let texto = fs::read_to_string(&v.artefacto).unwrap();
        // La gramática golden de export, sin una coma nueva.
        assert!(
            texto.starts_with("# Mapfile. Created by regrow\n#      pos        size  status\n"),
            "{texto}"
        );
        let filas: Vec<&str> = texto.lines().filter(|l| !l.starts_with('#')).collect();
        // La leyenda es la de ddrescue 1.23+ (export_text): pendiente → `?`.
        assert_eq!(filas, vec!["0x00032000  0x00006400  ?"], "{filas:?}");
        // El maestro, byte a byte el mismo archivo que era.
        assert_eq!(fs::read(&mp).unwrap(), antes);
        // El artefacto es un mapfile de texto legible por el verbo de siempre.
        let re = crate::mapfile::MapFile::import_text(&v.artefacto, 1000).unwrap();
        assert_eq!(re.sector_count, 1000);
        let (g, f, s, _u) = re.stats();
        assert_eq!((g, f, s), (0, 50, 0), "{filas:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_artefacto_declara_pendientes_los_huecos_del_maestro_en_la_ventana() {
        // Un islote puede ser un hueco del maestro (nunca mapeado). El artefacto
        // tiene que declararlo pendiente con la misma regla con la que ISLOTES lo
        // contó; sin eso el motor rechazaría el artefacto «sin rangos
        // utilizables» y la ventana no se podría lanzar (destapado en el smoke
        // PTY sobre el fixture).
        let dir = temp_dir("artefactohueco");
        let mut m = crate::mapfile::MapFile::new(1000);
        m.set(100, 300, crate::mapfile::MapStatus::Good, 0);
        m.set(900, 100, crate::mapfile::MapStatus::Good, 0);
        let mp = dir.join("hueco.map");
        m.save(&mp).unwrap();
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        // islands(): 400..900 y 0..100 son huecos ⇒ pendientes, por tamaño primero
        st.marcados = vec![0, 1];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        assert_eq!((v.start, v.end, v.tramos), (0, 900, 2), "{v:?}");
        escribir_artefacto_ventana(&mapa, &v).unwrap();

        let texto = fs::read_to_string(&v.artefacto).unwrap();
        let filas: Vec<&str> = texto.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            filas,
            vec![
                "0x00000000  0x0000c800  ?", // 0..100   hueco declarado pendiente
                "0x0000c800  0x00025800  +", // 100..400 sano: declarado, no barrido
                "0x00032000  0x0003e800  ?", // 400..900 hueco declarado pendiente
            ],
            "{filas:?}"
        );
        // El artefacto se relée con el verbo de siempre y deja los dos tramos.
        let re = crate::mapfile::MapFile::import_text(&v.artefacto, 1000).unwrap();
        let pendientes = [crate::mapfile::MapStatus::Failed, crate::mapfile::MapStatus::Scraped];
        let tramos = re.pending_ranges(v.start as u64, v.end as u64, &pendientes);
        assert_eq!(tramos, vec![(0, 100), (400, 500)], "{tramos:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_cierre_de_una_ventana_sabe_si_el_maestro_sigue_con_islotes() {
        // La pasada-ventana anota en el artefacto: el maestro NO cambia. El
        // cierre no puede decir «no queda nada pendiente» mientras el maestro
        // sigue declarando islotes — y tampoco puede ofrecerlos si ya no hay.
        let dir = temp_dir("cierremaestro");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marcados = vec![1];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        // Sin ventana en trámite el cierre decide solo con el checkpoint.
        assert!(!maestro_pendiente(None));
        // Con ventana y un maestro que aún declara islotes: el cierre los ofrece.
        assert!(maestro_pendiente(Some(&v)));
        // Un maestro sin islotes no los ofrece.
        let mut limpio = crate::mapfile::MapFile::new(1000);
        limpio.set(0, 1000, crate::mapfile::MapStatus::Good, 0);
        let mp_limpio = dir.join("limpio.map");
        limpio.save(&mp_limpio).unwrap();
        let v2 = VentanaIslotes {
            maestro: mp_limpio.clone(),
            artefacto: dir.join("limpio.map.window.map"),
            ..v.clone()
        };
        assert!(!maestro_pendiente(Some(&v2)));
        // Un maestro ilegible no se niega: ISLOTES dirá la palabra honesta.
        let v3 = VentanaIslotes {
            maestro: dir.join("no-existe.map"),
            artefacto: dir.join("no-existe.map.window.map"),
            ..v.clone()
        };
        assert!(maestro_pendiente(Some(&v3)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_anuncio_de_la_ventana_dice_ventana_artefacto_y_puertas_intactas() {
        let dir = temp_dir("anuncio");
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marcados = vec![1];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        let l = ventana_lines(&v, &mp);
        assert!(
            l[0].contains("1 marked islet")
                && l[0].contains("400..450")
                && l[0].contains("50 sectors"),
            "{l:#?}"
        );
        assert!(l.iter().any(|x| x.contains("fase3.map") && x.contains("fase3.map.window.map")), "{l:#?}");
        assert!(l.iter().any(|x| x.contains("master map is NOT edited")), "{l:#?}");
        assert!(
            l.iter().any(|x| x.contains("without prescan") && x.contains("jobs")),
            "las puertas del motor se heredan, no se reescriben: {l:#?}"
        );
        assert!(l.iter().any(|x| x.contains("Enter launch") && x.contains("Esc discard")), "{l:#?}");
        assert!(
            !l.iter().any(|x| x.chars().count() > 75),
            "ninguna fila del anuncio desborda el frame: {l:#?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_lanzamiento_de_la_ventana_muestra_el_bisturi_y_hereda_las_puertas() {
        let dir = temp_dir("lanzaventana");
        let (img, ctx) = ctx_imagen(&dir, "v.img", 1000);
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let mapa = crate::mapfile::MapFile::load(&mp).unwrap();
        let mut st = state_con_islotes(&mapa);
        st.marcados = vec![1];
        let v = ventana_derivada(&st, &mp, &mapa).unwrap();
        let o = opts(img.clone(), &dir, 80);
        // El panel de lanzamiento VE la pasada quirúrgica que va a correr.
        let l = launch_lines(&st, &ctx, &o, Action::Regenerate, Some(&v));
        assert!(
            l.iter().any(|x| x.contains("surgery") && x.contains("fase3.map.window.map")),
            "{l:#?}"
        );
        let prescan = linea_de(&l, "prescan");
        assert!(prescan.contains("OFF"), "{prescan}");
        let jobs = linea_de(&l, "jobs");
        assert!(jobs.contains("OFF"), "{jobs}");
        assert!(
            l.iter().any(|x| x.contains("400..450")),
            "el panel dice el tramo: {l:#?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_pasada_ventana_derivada_toca_su_tramo_y_jamas_el_maestro() {
        let dir = temp_dir("pasadaventana");
        let img = dir.join("v.img");
        fs::write(&img, vec![0xA5u8; 1000 * 512]).unwrap();
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let antes_maestro = fs::read(&mp).unwrap();
        let antes_imagen = fs::read(&img).unwrap();
        let mut o = opts(img.clone(), &dir, 81);
        o.map_path = Some(mp.clone());
        // 9 experto · 7 islotes · «2» marca el islote 400..450 · l ventana ·
        // Enter lanzar · Enter ejecutar · y (la puerta de regenerate con medio
        // sin confirmar) · la pasada cierra sin pendientes · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n7\n2\nl\n\n\ny\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);

        // El maestro sigue siendo exactamente el archivo que era.
        assert_eq!(fs::read(&mp).unwrap(), antes_maestro, "el mapa maestro NO se edita");
        let artefacto = dir.join("fase3.map.window.map");
        let resultados = dir.join("fase3.map.window.map.regrow.map");
        assert!(artefacto.exists(), "el artefacto derivado debía escribirse");
        // El plan de tramos viajó en su sidecar y la pasada lo limpió al cerrar.
        assert!(
            crate::state::RangePlan::load(&crate::state::ranges_path(&o.log_dir, 81)).is_err(),
            "el plan de tramos quedó rezagado"
        );
        // El log del motor dice hasta dónde llegó la pasada: el borde del tramo.
        let log = fs::read_to_string(o.log_dir.join("DISK81.LOG")).expect("el motor escribió su log");
        assert!(log.contains("449=L1"), "{log}");
        assert!(!log.contains("999=L1"), "la pasada barriera el disco entero: {log}");
        // El mapa de resultados es el del artefacto (nunca el maestro) y conoce
        // su dominio: los 50 sectores del tramo anotados, el resto sin mapear.
        let res = crate::mapfile::MapFile::load(&resultados).expect("el mapa de resultados");
        assert_eq!(res.sector_count, 1000);
        let (g, f, s, u) = res.stats();
        assert_eq!(g + f + s, 50, "{g} {f} {s} {u}");
        assert_eq!(u, 950);
        // El medio: la pasada reescribe lo que lee; una imagen sana sale igual.
        assert_eq!(fs::read(&img).unwrap(), antes_imagen);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_ventana_reanuda_sus_tramos_desde_el_sidecar_sin_pedir_el_maestro() {
        // Estado de campo: una pasada-ventana quedó interrumpida en el sector
        // 424 y dejó su checkpoint, su plan de tramos y su mapa de resultados.
        // Relanzar la misma ventana debe retomar EN 425 (el sidecar manda) sin
        // volver a dar el mapfile y sin rehacer lo ya reparado.
        let dir = temp_dir("ventanaresume");
        let img = dir.join("v.img");
        fs::write(&img, vec![0xA5u8; 1000 * 512]).unwrap();
        let mp = mapa_de_islotes(&dir, "fase3.map");
        let artefacto = dir.join("fase3.map.window.map");
        let resultados = dir.join("fase3.map.window.map.regrow.map");
        let mut o = opts(img.clone(), &dir, 82);
        o.map_path = Some(mp.clone());
        let cp = crate::state::Checkpoint {
            mode: RunMode::Regenerate,
            start: 400,
            end: 450,
            last_sector: 424,
            stats: crate::engine::EngineStats::default(),
            unit: 82,
        };
        cp.save(&crate::state::state_path(&o.log_dir, 82)).unwrap();
        let mut previo = crate::mapfile::MapFile::new(1000);
        previo.set(400, 25, crate::mapfile::MapStatus::Good, 0);
        previo.save(&resultados).unwrap();
        let rp = crate::state::RangePlan {
            mode: RunMode::Regenerate,
            unit: 82,
            window_start: 400,
            window_end: 450,
            source: artefacto.to_string_lossy().into_owned(),
            result_map: resultados.to_string_lossy().into_owned(),
            ranges: vec![(400, 450)],
        };
        rp.save(&crate::state::ranges_path(&o.log_dir, 82)).unwrap();

        // 9 experto · 7 islotes · «2» marca 400..450 · l ventana · Enter lanzar ·
        // Enter ejecutar · y (regenerar con medio sin confirmar) · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"9\n7\n2\nl\n\n\ny\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);

        // El log del motor dice dónde empezó de verdad la pasada: en el sector
        // que dejó el checkpoint, no en el arranque del tramo.
        let log = fs::read_to_string(o.log_dir.join("DISK82.LOG")).expect("el motor escribió su log");
        assert!(log.contains("425=S1"), "la pasada no reanudó: {log}");
        assert!(!log.contains("400=S1"), "la pasada rehízo el tramo ya recorrido: {log}");
        assert!(log.contains("449=L1"), "{log}");
        // El mapa de resultados es el MISMO del sidecar: conserva lo ya reparado
        // y anota lo que la reanudación completó.
        let res = crate::mapfile::MapFile::load(&resultados).expect("el mapa de resultados");
        let (g, f, s, u) = res.stats();
        assert_eq!((g, f, s), (50, 0, 0), "{g} {f} {s} {u}");
        assert_eq!(u, 950);
        // La reanudación no dependió del maestro: este sigue byte a byte intacto
        // y el plan de tramos se cerró con la pasada.
        assert_eq!(artefacto.exists(), true);
        assert!(
            crate::state::RangePlan::load(&crate::state::ranges_path(&o.log_dir, 82)).is_err(),
            "el plan de tramos quedó rezagado"
        );
        assert!(
            crate::state::load_pending(&o.log_dir, 82).unwrap().is_none(),
            "el checkpoint debió cerrarse con la pasada completa"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_menu_lista_islotes_los_marca_y_baja_a_la_ventana_derivada() {
        // experto → 7 · nº marcar · l ventana (aviso hasta la pasada-ventana) ·
        // Esc a casa · 0 salir.
        let dir = temp_dir("islotesmenu");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 1000 * 512]).unwrap();
        let mp = mapa_de_islotes(&dir, "i.map");
        let mut o = opts(img, &dir, 21);
        o.map_path = Some(mp);
        let mut io = ScriptIO::new(vec!["9", "7", "1", "l", "esc", "esc", "0"]);
        assert_eq!(run_with(&mut io, &mut TextRenderer, &o), ExitCode::SUCCESS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn islotes_sin_mapfile_declinan_con_la_palabra_honesta() {
        let dir = temp_dir("islotesnomap");
        let img = dir.join("i.img");
        fs::write(&img, vec![0u8; 8 * 512]).unwrap();
        let o = opts(img, &dir, 22);
        let mut io = ScriptIO::new(vec!["9", "7", "esc", "0"]);
        assert_eq!(run_with(&mut io, &mut TextRenderer, &o), ExitCode::SUCCESS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_cierre_con_pendientes_aterriza_en_islotes_sin_rebotar_al_menú() {
        // Estado de campo: una pasada anterior quedó interrumpida dejando su
        // checkpoint (DISK78.state) y su plan de tramos (DISK78.ranges). El
        // menú NO puede reanudar un plan quirúrgico (red de seguridad del
        // motor: barrer el rango volvería a tocar lo que el mapa declara sano),
        // así que la pasada se rehúsa y el checkpoint sobrevive — exactamente el
        // caso en que el cierre debe llevar a ISLOTES, no al menú.
        let dir = temp_dir("cierreislotes");
        let img = dir.join("c.img");
        fs::write(&img, vec![0xA5u8; 16 * 512]).unwrap();
        let mut m = crate::mapfile::MapFile::new(16);
        m.set(0, 4, crate::mapfile::MapStatus::Good, 0);
        m.set(4, 12, crate::mapfile::MapStatus::Scraped, 3);
        let mp = dir.join("c.map");
        m.save(&mp).unwrap();
        let mut o = opts(img.clone(), &dir, 78);
        o.map_path = Some(mp.clone());
        let cp = crate::state::Checkpoint {
            mode: RunMode::Scan,
            start: 0,
            end: 16,
            last_sector: 4,
            stats: crate::engine::EngineStats::default(),
            unit: 78,
        };
        cp.save(&crate::state::state_path(&o.log_dir, 78)).unwrap();
        let rp = crate::state::RangePlan {
            mode: RunMode::Scan,
            unit: 78,
            window_start: 0,
            window_end: 16,
            source: "c.map".into(),
            result_map: "c.map".into(),
            ranges: vec![(4, 16)],
        };
        rp.save(&crate::state::ranges_path(&o.log_dir, 78)).unwrap();
        // 2 = solo escanear · Enter ejecutar · «y» reanudar (el rango lo toma el
        // checkpoint: no se pregunta) · la pasada se rehúsa → cierre CON
        // pendientes → la máquina decide Enter → ISLOTES: «1» marcar · «l» la
        // ventana derivada (aviso hasta el artefacto) · esc volver · 0 salir.
        let code = run_cursor(std::io::Cursor::new(b"2\n\ny\n1\nl\nesc\n0\n"), &o);
        assert_eq!(code, ExitCode::SUCCESS);
        // El checkpoint pendiente sobrevivió INTACTO. Si el cierre hubiera
        // rebotado al menú, el «1» de la lista habría lanzado una reparación:
        // esa pasada habría reescrito (o borrado al completar) este checkpoint.
        let cp2 = load_pending(&o.log_dir, 78)
            .unwrap()
            .expect("el checkpoint pendiente sigue ahí");
        assert_eq!(
            (cp2.mode, cp2.unit, cp2.last_sector),
            (RunMode::Scan, 78, 4),
            "{cp2:?}"
        );
        assert!(
            !o.log_dir.join("DISK78.LOG").exists(),
            "ninguna pasada adicional corrió: {cp2:?}"
        );
        // El maestro no se tocó: sigue con su islote agotado de 12 sectores.
        let map = crate::mapfile::MapFile::load(&mp).expect("el maestro sigue legible");
        let islas = map.islands();
        assert_eq!(islas.len(), 1, "{islas:?}");
        assert_eq!((islas[0].start, islas[0].len), (4, 12), "{islas:?}");
        assert_eq!(fs::read(&img).unwrap(), vec![0xA5u8; 16 * 512], "el menú no escribió el medio");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mapas_y_smart_degradan_a_nota_honest() {        // el bucle los imprime y vuelve; basta con que las filas existan
        assert!(group_lines(Group::Medio)[1].contains("SMART"));
        // T17 reemplaza el cartel transitorio «por ahora desde la CLI» por
        // el submenú funcional que fija el mockup (stats/diff/export/import/
        // annotate/surfmap); la gramática export/import sigue siendo golden.
        let v = group_lines(Group::Mapas);
        for (i, clave) in [(1, "Stats"), (2, "Diff"), (3, "Export"), (4, "Import")] {
            assert!(v[i].contains(clave), "{v:#?}");
        }
        assert!(v[5].contains("annotate"), "annotate aún honestamente CLI: {v:#?}");
        assert!(v[6].contains("8192"), "surfmap anunciado con validación: {v:#?}");
        // MapasItem existe para el viewer vivo
        let _ = MapasItem::Stats;
    }

    #[test]
    fn el_speedtest_del_menu_cronometra_sin_escribir_nada() {
        // El lanzamiento speedtest del menú usa el mismo camino que la CLI
        // (build_opts dentro) y es de SOLO LECTURA: sin log, sin checkpoint.
        let dir = temp_dir("speedmenu");
        let img = dir.join("s.img");
        fs::write(&img, vec![0xA5u8; 512 * 64]).unwrap();
        let mut o = opts(img, &dir, 7);
        assert_eq!(run_speedtest_view(&mut o, false), ExitCode::SUCCESS, "lineal");
        assert_eq!(run_speedtest_view(&mut o, true), ExitCode::SUCCESS, "seek");
        // ninguna escritura: ni registros ni checkpoint en el log-dir
        let diskstats = dir.join("diskstats");
        let vacio = !diskstats.exists()
            || diskstats.read_dir().map(|mut d| d.next().is_none()).unwrap_or(false);
        assert!(vacio, "speedtest no debe dejar registros ni checkpoint");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn las_vistas_smart_y_selftest_de_una_imagen_dice_la_verdad() {
        // Sin dispositivo no hay SMART ni selftest: el menú reutiliza la
        // palabra y el código de la CLI, sin inventar una lectura falsa.
        let dir = temp_dir("smartmenu");
        let img = dir.join("x.img");
        fs::write(&img, vec![0u8; 512]).unwrap();
        let o = opts(img, &dir, 8);
        assert_eq!(run_smart_view(&o), ExitCode::from(2));
        assert_eq!(run_selftest_view(&o, None), ExitCode::from(2));
        assert_eq!(
            run_selftest_view(&o, Some(SelftestKind::Corto)),
            ExitCode::from(2)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Teclas y líneas preguionadas (para flujos cuya ruta de salida se conoce
    /// en tiempo de test, donde `from_cursor` con `&'static [u8]` no alcanza).
    struct ScriptIO {
        guion: std::collections::VecDeque<String>,
    }
    impl ScriptIO {
        fn new<I, S>(lines: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: Into<String>,
        {
            ScriptIO {
                guion: lines.into_iter().map(Into::into).collect(),
            }
        }
    }
    impl KeyIO for ScriptIO {
        fn read_key(&mut self, _prompt: &str) -> Option<Key> {
            self.guion.pop_front().map(|l| key_from_line(&l))
        }
        fn ask_line(&mut self, _prompt: &str) -> Option<String> {
            self.guion.pop_front()
        }
    }

    #[test]
    fn el_visor_fs_navega_y_muestra_hex_sin_escribir_nada() {
        // Forense · fs: el visor recorre la mini NTFS (seleccionar · bajar ·
        // hex · subir) y es de solo lectura: la imagen no cambia ni un byte
        // y no deja registros.
        let dir = temp_dir("fsview");
        let (mut mem, _) = crate::fsops::tests::mini_imagen();
        let img = dir.join("v.img");
        fs::write(&img, &mem.data).unwrap();
        let mapa = crate::fsops::tests::mini_mapa();
        let mp = dir.join("v.map");
        mapa.save(&mp).unwrap();
        let antes = fs::read(&img).unwrap();
        let mut o = opts(img.clone(), &dir, 9);
        o.map_path = Some(mp);
        let guion = vec!["1", "d", "v", "u", "esc"];
        let mut io = ScriptIO::new(guion);
        run_fs_viewer(&mut io, &o);
        let despues = fs::read(&img).unwrap();
        assert_eq!(antes, despues, "el visor es de solo lectura");
        assert!(!dir.join("diskstats").exists(), "el visor no escribe registros");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_del_menu_elige_modo_y_deja_manifiesto_sin_tocar_la_imagen() {
        // El modo elegido en el panel (aquí CARVING) se traduce al --carve de
        // la CLI; la salida lleva el manifiesto DFXML propio y lo recuperado,
        // y la imagen fuente queda byte a byte intacta.
        let dir = temp_dir("recmenu");
        let (mut mem, _) = crate::fsops::tests::mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("r.img");
        fs::write(&img, &mem.data).unwrap();
        let mut mapa = crate::fsops::tests::mini_mapa();
        mapa.set(80, 32, crate::mapfile::MapStatus::Good, 0); // hola.txt completo
        let mp = dir.join("r.map");
        mapa.save(&mp).unwrap();
        let antes = fs::read(&img).unwrap();
        let out = dir.join("out");
        let mut o = opts(img.clone(), &dir, 10);
        o.map_path = Some(mp.clone());

        let mut a = AppState::nuevo(vec![], vec![]);
        a.screen = Screen::Launch(Action::Recover);
        assert_eq!(a.recover_mode, RecoverMode::Metadatos);
        a.next(Key::Char('c'));
        assert_eq!(a.recover_mode, RecoverMode::Carving);

        let mut io = ScriptIO::new(vec![out.to_str().unwrap()]);
        run_recover_view(&mut io, &o, a.recover_mode);
        assert!(out.join("MANIFIESTO.jsonl").exists(), "manifiesto jsonl");
        assert!(out.join("MANIFIESTO.xml").exists(), "manifiesto DFXML");
        let hola = out.join("hola.txt");
        let bytes = fs::read(&hola).expect("hola.txt recuperado bajo out");
        assert_eq!(bytes.len(), 2048);
        assert!(bytes.iter().all(|b| *b == 0xA5));
        let despues = fs::read(&img).unwrap();
        assert_eq!(antes, despues, "recover jamás toca la imagen");
        assert_eq!(antes, mem.data, "el mapfile tampoco se reescribe");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_menu_lanza_recover_forensico_de_punta_a_punta() {
        // Menú simple → experto → FORENSE · recover → Enter (sin puerta: no
        // hay palabra que teclear) → directorio de salida → recuperación con
        // manifiesto → Esc a grupo → 0 salir. La imagen y el mapa intactos.
        let dir = temp_dir("menurec");
        let (mut mem, _) = crate::fsops::tests::mini_imagen();
        for s in 80..112 {
            mem.data[s * 512..s * 512 + 512].fill(0xA5);
        }
        let img = dir.join("m.img");
        fs::write(&img, &mem.data).unwrap();
        let mut mapa = crate::fsops::tests::mini_mapa();
        mapa.set(80, 32, crate::mapfile::MapStatus::Good, 0);
        let mp = dir.join("m.map");
        mapa.save(&mp).unwrap();
        let antes = fs::read(&img).unwrap();
        let out = dir.join("out");
        let mut o = opts(img.clone(), &dir, 42);
        o.map_path = Some(mp);
        let guion = vec![
            "9".to_string(),
            "3".to_string(),
            "2".to_string(),
            String::new(),
            out.to_string_lossy().into_owned(),
            "esc".to_string(),
            "0".to_string(),
        ];
        let mut io = ScriptIO::new(guion);
        let code = run_with(&mut io, &mut TextRenderer, &o);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.join("MANIFIESTO.jsonl").exists());
        assert!(out.join("MANIFIESTO.xml").exists());
        assert_eq!(fs::read(out.join("hola.txt")).unwrap().len(), 2048);
        assert_eq!(fs::read(&img).unwrap(), antes, "la imagen queda intacta");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_panel_de_recover_anuncia_modo_teclas_y_la_promesa() {
        let dir = temp_dir("panel_recover");
        let (_, ctx) = ctx_imagen(&dir, "img.raw", 8);
        let o = opts(dir.join("img.raw"), &dir, 77);
        let mut state = AppState::nuevo(vec![], vec![]);
        state.screen = Screen::Launch(Action::Recover);
        let v = launch_lines(&state, &ctx, &o, Action::Recover, None);
        assert!(
            v.iter().any(|l| l.contains("METADATA")),
            "default anunciado: {v:#?}"
        );
        state.next(Key::Char('c'));
        let v = launch_lines(&state, &ctx, &o, Action::Recover, None);
        assert!(v.iter().any(|l| l.contains("CARVING")), "modo elegido: {v:#?}");
        assert!(
            v.iter().any(|l| l.contains("never renames/moves/deletes")),
            "la promesa de la spec está en el panel: {v:#?}"
        );
        assert!(
            v.iter().any(|l| l.contains("MANIFIESTO")),
            "el manifiesto DFXML se anuncia: {v:#?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forense_anuncia_el_visor_con_teclas_y_recover_con_modos() {
        let v = group_lines(Group::Forense);
        assert!(v[1].contains("[D]") && v[1].contains("hex"), "{v:#?}");
        // el anuncio usa el estilo de teclas del mockup ([M]etadatos): se
        // comparan los modos sin los corchetes.
        let rec: String = v[2]
            .chars()
            .filter(|c| *c != '[' && *c != ']')
            .collect::<String>()
            .to_lowercase();
        assert!(rec.contains("metadata") && rec.contains("carving"), "{v:#?}");
    }

    /// Mapfile de prueba con mezcla de estados (bueno/duro/rascado) y el
    /// dominio cubierto por entradas: el export solo escribe filas existentes,
    /// y el import sin --domain deriva el dominio de esas filas (gramática CLI).
    fn mapa_de_prueba(dir: &PathBuf, nombre: &str) -> PathBuf {
        let mut m = crate::mapfile::MapFile::new(4096);
        m.set(0, 100, crate::mapfile::MapStatus::Good, 0);
        m.set(100, 50, crate::mapfile::MapStatus::Failed, 0);
        m.set(150, 10, crate::mapfile::MapStatus::Scraped, 2);
        m.set(160, 3936, crate::mapfile::MapStatus::Failed, 0);
        let p = dir.join(nombre);
        m.save(&p).unwrap();
        p
    }

    #[test]
    fn los_viewers_de_mapas_reutilizan_el_verbo_cli_y_no_tocan_el_mapa() {
        let dir = temp_dir("mapasview");
        let mp = mapa_de_prueba(&dir, "m.map");
        let antes = fs::read(&mp).unwrap();
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp.clone());
        let mut io = ScriptIO::new(Vec::<String>::new());
        assert_eq!(
            run_maps_view(&mut io, &o, MapasItem::Stats),
            ExitCode::SUCCESS,
            "stats es el informe de la CLI"
        );
        assert_eq!(fs::read(&mp).unwrap(), antes, "stats no escribe");
        // sin mapfile señalado el viewer declina con la palabra honesta
        let mut o2 = opts(dir.join("x.img"), &dir, 55);
        o2.map_path = None;
        let mut io2 = ScriptIO::new(Vec::<String>::new());
        assert_eq!(
            run_maps_view(&mut io2, &o2, MapasItem::Stats),
            ExitCode::from(2),
            "sin --map no hay viewer que inventar"
        );
        // annotate aún no es viewer vivo: declinación honesta (M17)
        let mut io3 = ScriptIO::new(Vec::<String>::new());
        assert_ne!(
            run_maps_view(&mut io3, &o, MapasItem::Annotate),
            ExitCode::SUCCESS
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_diff_del_menu_pide_segundo_mapa_o_declina() {
        let dir = temp_dir("mapadiff");
        let mp = mapa_de_prueba(&dir, "a.map");
        let mp2 = mapa_de_prueba(&dir, "b.map");
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp);
        let mut io = ScriptIO::new(vec![mp2.to_string_lossy().into_owned()]);
        assert_eq!(run_maps_view(&mut io, &o, MapasItem::Diff), ExitCode::SUCCESS);
        let mut io2 = ScriptIO::new(Vec::<String>::new());
        assert_ne!(
            run_maps_view(&mut io2, &o, MapasItem::Diff),
            ExitCode::SUCCESS,
            "sin segundo mapa no hay comparación honesta"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_export_del_menu_saca_texto_ddrescue_y_el_import_vuelve_al_mismo_estado() {
        // La gramática export/import es la golden de mapfile: el menú solo
        // pregunta las rutas, jamás reescribe el formato.
        let dir = temp_dir("mapaexpo");
        let mp = mapa_de_prueba(&dir, "m.map");
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp.clone());
        let txt = dir.join("exp.txt");
        let mut io = ScriptIO::new(vec![txt.to_string_lossy().into_owned()]);
        assert_eq!(
            run_maps_view(&mut io, &o, MapasItem::Export),
            ExitCode::SUCCESS
        );
        let texto = fs::read_to_string(&txt).unwrap();
        assert!(texto.contains("# Mapfile. Created by regrow"));
        assert!(texto.contains("0x00000000  0x0000c800"), "{texto}");

        // import: destino vacío = <texto>.map al lado; el estado debe volver idéntico
        let mut io2 = ScriptIO::new(vec![txt.to_string_lossy().into_owned(), String::new()]);
        assert_eq!(
            run_maps_view(&mut io2, &o, MapasItem::Import),
            ExitCode::SUCCESS
        );
        let original = crate::mapfile::MapFile::load(&mp).unwrap();
        let round = crate::mapfile::MapFile::load(&dir.join("exp.txt.map")).unwrap();
        assert_eq!(round.sector_count, original.sector_count);
        assert_eq!(round.stats(), original.stats(), "ida y vuelta sin pérdida");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn la_resolucion_del_surfmap_se_valida_de_16_a_8192() {
        assert_eq!(surfmap_cells(""), Some(1024));
        assert_eq!(surfmap_cells("2048"), Some(2048));
        assert_eq!(surfmap_cells("16"), Some(16));
        assert_eq!(surfmap_cells("8192"), Some(8192));
        assert_eq!(surfmap_cells("15"), None);
        assert_eq!(surfmap_cells("8193"), None);
        assert_eq!(surfmap_cells("abc"), None);
    }

    #[test]
    fn el_surfmap_del_menu_dibuja_el_estado_del_mapa_en_html() {
        // Lanzamiento ligero: el mapa señala el dominio; la resolución se
        // valida en el menú y la salida se muestra al operador.
        let dir = temp_dir("surfmenu");
        let mp = mapa_de_prueba(&dir, "s.map");
        let mut o = opts(dir.join("x.img"), &dir, 55);
        o.map_path = Some(mp);
        let html = dir.join("surf.html");
        let mut io = ScriptIO::new(vec![
            "2048".to_string(),
            html.to_string_lossy().into_owned(),
        ]);
        assert_eq!(
            run_maps_view(&mut io, &o, MapasItem::Surfmap),
            ExitCode::SUCCESS
        );
        let doc = fs::read_to_string(&html).unwrap();
        assert!(doc.contains("<html") || doc.contains("<!DOCTYPE"), "{doc}");
        // resolución fuera de rango: nota honesta y default 1024, sin re-preguntar
        let html2 = dir.join("surf2.html");
        let mut io2 = ScriptIO::new(vec![
            "15".to_string(),
            html2.to_string_lossy().into_owned(),
        ]);
        assert_eq!(
            run_maps_view(&mut io2, &o, MapasItem::Surfmap),
            ExitCode::SUCCESS
        );
        assert!(html2.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
