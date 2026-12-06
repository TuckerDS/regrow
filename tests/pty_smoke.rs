#![cfg(all(unix, feature = "ui"))]
//! T27 (spec 006): smokes PTY finales contra el binario real.
//!
//! Abre un pseudo-terminal con `posix_openpt` (libc puro, sin crates), monta
//! el binario de regrow sobre su lado slave y lo maneja como un operador:
//!
//!   1. panic forzado en plena pantalla viva ⇒ la terminal vuelve a ser
//!      usable: el hook de `guard` sale de la alt-screen ANTES de imprimir
//!      el fallo (RF-7). Disparador: `REGROW_PTY_PANIC=1`, que solo existe
//!      en builds de debug.
//!   2. terminal de 40×10 (por debajo del umbral 80×24) ⇒ degrada al menú
//!      de texto plano SIN tocar la pantalla alternativa (RNF-4).
//!   3. ESC en plena pasada regenerando con `--sync sector` ⇒ checkpoint en
//!      disco en menos de 60 s (RF-6).
//!   4. arranque pelado en terminal capaz ⇒ menú vivo que abre en la
//!      pantalla OBJETIVO (selector único, sin pregunta plana; T28) y el
//!      verbo `menu` (lo destapó la sesión A1 de campo 2026-12-03).
//!   5. resize en caliente (T35, RF-12) ⇒ repinta sin tecla, degrada a plano
//!      SIN restos bajo el mínimo y recupera el panel vivo al agrandar
//!      (el defecto que destapó el campo A7 2026-12-04).
//!   6. terminal caída (T31, RF-13) ⇒ el binario sale limpio en segundos;
//!      jamás clavado en `read()` sobre el fd muerto (los huérfanos que
//!      quemaron horas de CPU el 3 y el 4 dic).
//!
//! Son `#[ignore]`: necesitan pseudo-terminal y binario de debug. Se
//! ejecutan a propósito con `cargo test --test pty_smoke -- --ignored`.

use std::os::unix::process::CommandExt;
use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const O_RDWR: c_int = 2;
#[cfg(target_os = "macos")]
const O_NOCTTY: c_int = 0x0100;
#[cfg(target_os = "macos")]
const O_NONBLOCK: c_int = 0x4;
#[cfg(target_os = "linux")]
const O_NOCTTY: c_int = 0x0004_0000;
#[cfg(target_os = "linux")]
const O_NONBLOCK: c_int = 0x0800;
// F_GETFL/F_SETFL valen igual en macOS y Linux (fcntl.h)
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
#[cfg(target_os = "macos")]
const TIOCSWINSZ: c_ulong = 0x8008_7467;
#[cfg(target_os = "linux")]
const TIOCSWINSZ: c_ulong = 0x0000_5414;

#[repr(C)]
struct WinSize {
    rows: u16,
    cols: u16,
    xpix: u16,
    ypix: u16,
}

extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname(fd: c_int) -> *const c_char;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn dup2(src: c_int, dst: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
}

const SIGWINCH: c_int = 28; // el mismo número en macOS y Linux

fn dir_de(prueba: &str) -> PathBuf {
    std::env::temp_dir().join(format!("regrow_t27_{}_{}", std::process::id(), prueba))
}

unsafe fn abrir_pty(cols: u16, rows: u16) -> (c_int, c_int) {
    let master = posix_openpt(O_RDWR | O_NOCTTY);
    assert!(master >= 0, "posix_openpt falló");
    assert_eq!(grantpt(master), 0, "grantpt falló");
    assert_eq!(unlockpt(master), 0, "unlockpt falló");
    let nombre = ptsname(master);
    assert!(!nombre.is_null(), "ptsname falló");
    let slave = open(nombre, O_RDWR | O_NOCTTY);
    assert!(slave >= 0, "open del slave falló");
    let ws = WinSize { rows, cols, xpix: 0, ypix: 0 };
    assert_eq!(ioctl(slave, TIOCSWINSZ, &ws), 0, "TIOCSWINSZ falló");
    let flags = fcntl(master, F_GETFL);
    assert!(flags >= 0);
    assert_eq!(fcntl(master, F_SETFL, flags | O_NONBLOCK), 0, "O_NONBLOCK falló");
    (master, slave)
}

/// El binario entra con stdin/stdout/stderr apuntando al slave del PTY,
/// como cualquier programa colgado de una terminal de verdad.
unsafe fn lanzar(master: c_int, slave: c_int, args: &[&str], envs: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_regrow"));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("TERM", "xterm-256color")
        .env("LANG", "C")
        .env_remove("LC_ALL")
        .env_remove("COLUMNS")
        .env_remove("LINES");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.pre_exec(move || {
        if dup2(slave, 0) < 0 || dup2(slave, 1) < 0 || dup2(slave, 2) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        close(slave);
        close(master);
        Ok(())
    });
    cmd.spawn().expect("el binario debe arrancar sobre el PTY")
}

unsafe fn teclear(master: c_int, bytes: &[u8]) {
    let n = write(master, bytes.as_ptr() as *const c_void, bytes.len());
    assert!(n >= 0, "el teclado al PTY fue rechazado");
}

/// Vacía el master sin bloquear. `Ok(true)` = todavía hay trato; `false` =
/// el lado slave cerró (EOF en macOS, EIO en Linux).
unsafe fn drain(master: c_int, out: &mut Vec<u8>) -> bool {
    let mut buf = [0u8; 8192];
    loop {
        let n = read(master, buf.as_mut_ptr() as *mut c_void, buf.len());
        if n > 0 {
            out.extend_from_slice(&buf[..n as usize]);
        } else {
            return false;
        }
    }
}

fn encontrar(agujas: &[u8], needle: &[u8]) -> Option<usize> {
    agujas.windows(needle.len()).position(|w| w == needle)
}

unsafe fn esperar_hijo(child: &mut Child, master: c_int, segundos: u64) -> Option<std::process::ExitStatus> {
    let t0 = Instant::now();
    loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            return Some(st);
        }
        drain(master, &mut Vec::new());
        if t0.elapsed() > Duration::from_secs(segundos) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

unsafe fn limpiar(master: c_int, slave: c_int) {
    close(master);
    close(slave);
}

/// El último frame pintado (desde el `Clear(All)` que lo abre): buscar en el
/// búfer acumulado no demuestra que una pantalla HAYA CAMBIADO — hay que
/// buscar en el frame que el operador está viendo ahora.
unsafe fn ultimo_frame(v: &[u8]) -> &[u8] {
    const APERTURA: &[u8] = b"\x1b[2J";
    for i in (0..v.len().saturating_sub(APERTURA.len())).rev() {
        if &v[i..i + APERTURA.len()] == APERTURA {
            return &v[i..];
        }
    }
    v
}

/// Cambia el tamaño del PTY y entrega el señal al binario. El hijo no tiene
/// el PTY como terminal controladora (hereda los fds por dup2), así que el
/// kernel no le envía SIGWINCH por sí solo: el smoke lo envía a proceso, que
/// es exactamente lo que crossterm convierte en `Event::Resize`.
unsafe fn redimensionar(slave: c_int, pid: c_int, cols: u16, rows: u16) {
    let ws = WinSize { rows, cols, xpix: 0, ypix: 0 };
    assert_eq!(ioctl(slave, TIOCSWINSZ, &ws), 0, "TIOCSWINSZ (resize) falló");
    assert_eq!(kill(pid, SIGWINCH), 0, "el SIGWINCH debía llegar al binario");
}

#[test]
#[ignore = "smoke PTY (T27): pseudo-terminal real contra el binario de debug"]
fn el_panic_en_pantalla_viva_devuelve_la_terminal_usable() {
    let dir = dir_de("panic");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("img.raw"), vec![0x55u8; 512]).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let mut child = lanzar(
            master,
            slave,
            &["menu", img.to_str().unwrap(), "--log-dir", log.to_str().unwrap()],
            &[("REGROW_PTY_PANIC", "1")],
        );
        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            drain(master, &mut out);
            if encontrar(&out, b"REGROW-PANIC-SMOKE").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let st = esperar_hijo(&mut child, master, 5);
        limpiar(master, slave);

        let texto = String::from_utf8_lossy(&out);
        let entrada = encontrar(&out, b"\x1b[?1049h");
        let salida = encontrar(&out, b"\x1b[?1049l");
        let panic_idx = encontrar(&out, b"REGROW-PANIC-SMOKE");
        assert!(entrada.is_some(), "la interfaz viva debía entrar en alt-screen: {texto}");
        assert!(panic_idx.is_some(), "el disparador de smoke debía provocar el panic: {texto}");
        assert!(salida.is_some(), "la terminal debía salir de la alt-screen: {texto}");
        assert!(
            salida.unwrap() < panic_idx.unwrap(),
            "RF-7: el hook restaura ANTES de imprimir el fallo: {texto}"
        );
        assert!(encontrar(&out, b"\x1b[?25h").is_some(), "el cursor debía volver a ser visible");
        assert_eq!(st.map(|s| s.code()), Some(Some(101)), "un panic cierra con 101");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "smoke PTY (T27): 40×10 degrada al menú de texto sin alt-screen"]
fn la_terminal_diminuta_degrada_a_texto_plano() {
    let dir = dir_de("degrade");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("img.raw"), vec![0x55u8; 512]).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");

    unsafe {
        let (master, slave) = abrir_pty(40, 10);
        let mut child = lanzar(
            master,
            slave,
            &["menu", img.to_str().unwrap(), "--log-dir", log.to_str().unwrap()],
            &[],
        );
        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) {
            drain(master, &mut out);
            if encontrar(&out, b"non-interactive or tiny terminal").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            encontrar(&out, b"non-interactive or tiny terminal").is_some(),
            "debía degradar con aviso: {}",
            String::from_utf8_lossy(&out)
        );
        assert!(
            encontrar(&out, b"\x1b[?1049h").is_none(),
            "degradado está PROHIBIDO entrar en la pantalla alternativa: {}",
            String::from_utf8_lossy(&out)
        );

        // y el menú de texto responde a sus teclas normales: 0 = salir. En
        // modo degradado no hay raw mode: la línea canonical pide Enter.
        teclear(master, b"0\r");
        let st = esperar_hijo(&mut child, master, 10);
        limpiar(master, slave);
        assert!(st.is_some(), "el menú degradado no cerró con '0'");
        assert_eq!(st.unwrap().code(), Some(0), "salir de un menú degradado es un 0 limpio");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "smoke PTY (campo A1): el arranque desnudo abre el menú vivo en terminal capaz"]
fn arranque_desnudo_abre_el_menu_vivo() {
    // La sesión A1 de campo lo destapó: `regrow` pelado entraba al menú de
    // texto sin consultar la capacidad, aunque su propio comentario promete
    // «equivale a `regrow menu`». En una terminal capaz (120×40, TERM decente)
    // el pelado debe entrar en la alt-screen como el verbo `menu`.
    unsafe {
        let (master, slave) = abrir_pty(120, 40);
        let mut child = lanzar(master, slave, &[], &[]);
        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) {
            drain(master, &mut out);
            if encontrar(&out, b"\x1b[?1049h").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            encontrar(&out, b"\x1b[?1049h").is_some(),
            "el arranque pelado en terminal capaz debía abrir el menú vivo: {}",
            String::from_utf8_lossy(&out)
        );
        assert!(
            encontrar(&out, b"non-interactive or tiny terminal").is_none(),
            "120×40 con TERM=xterm-256color no debe degradar: {}",
            String::from_utf8_lossy(&out)
        );
        // Campo A1, tercera ronda (T28): en terminal viva NO debe existir
        // pregunta plana de unidad — la pantalla OBJETIVO del menú vivo es el
        // selector único. El arranque pelado debe mostrar el frame OBJETIVO.
        while t0.elapsed() < Duration::from_secs(8) {
            drain(master, &mut out);
            if encontrar(&out, b"OBJECTIVE SELECTION").is_some()
                || encontrar(&out, b"OBJETIVO SELECTION").is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            encontrar(&out, b"OBJECTIVE SELECTION").is_some()
                || encontrar(&out, b"OBJETIVO SELECTION").is_some(),
            "el pelado vivo debe abrir en la pantalla OBJETIVO, sin prompt plano: {}",
            String::from_utf8_lossy(&out)
        );
        assert!(
            encontrar(&out, b"unit: [no. from the list").is_none()
                && encontrar(&out, b"unidad: [n").is_none(),
            "en vivo está prohibida la pregunta plana de unidad (RF-1): {}",
            String::from_utf8_lossy(&out)
        );
        // Salida sin objetivo elegido: 'q' es la salida global y cierra limpio
        // desde el bootstrap. (No encadenar esc+q: la segunda letra llega dentro
        // de la ventana de desambiguación de crossterm y se lee como Alt-q.)
        thread::sleep(Duration::from_millis(600)); // lección T16: tecla con la
        teclear(master, b"q"); // pantalla ya redibujada; si no, se traga.
        let st = esperar_hijo(&mut child, master, 10);
        limpiar(master, slave);
        assert_eq!(st.map(|s| s.code()), Some(Some(0)), "el menú vivo cierra limpio con q");
    }
}

#[test]
#[ignore = "smoke PTY (campo A2): el visor deja su salida visible hasta una tecla"]
fn el_visor_deja_su_salida_visible() {
    // La sesión A2 de campo (2026-12-03) lo destapó: MEDIO→SMART imprimía su
    // rechazo honesto y el menú re-entraba en la alt-screen al instante,
    // tapando la salida — parecía no haber pasado nada. El visor debe QUEDARSE
    // en plano con su texto visible hasta que el operador pulse Enter.
    let dir = dir_de("visor");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("img.raw"), vec![0u8; 64 * 1024]).unwrap();
    let img = dir.join("img.raw");
    unsafe {
        let (master, slave) = abrir_pty(120, 40);
        // Objetivo elegido en el bootstrap vivo (r + ruta), NO por argumentos:
        // así viaja el bug de campo A2 — el visor CLI-equivalentes leía el
        // objetivo de `o` y este solo vivía en el ctx («the image or
        // --raw/--dev is missing»).
        let mut child = lanzar(master, slave, &[], &[]);
        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(900));
        drain(master, &mut out);
        teclear(master, b"r");
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, format!("{}\r", img.to_string_lossy()).as_bytes());
        std::thread::sleep(Duration::from_millis(700));
        drain(master, &mut out);
        // Ruta al visor MEDIO · SMART en modo experto: 9 → 5 → 1.
        teclear(master, b"9");
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"5");
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"1");
        let mut visto_pista = false;
        while t0.elapsed() < Duration::from_secs(10) {
            drain(master, &mut out);
            if encontrar(&out, b"return to the menu").is_some()
                || encontrar(&out, b"volver al men").is_some()
            {
                visto_pista = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            visto_pista,
            "el visor debía dejar su salida a la vista con pista de regreso: {}",
            String::from_utf8_lossy(&out)
        );
        assert!(
            encontrar(&out, b"is missing").is_none(),
            "el visor debe conocer el objetivo elegido en el menú: {}",
            String::from_utf8_lossy(&out)
        );
        // Fase speedtest (campo A2, tercera parte): (Group MEDIO→esc→experto
        // 1→6). El resumen de la ejecución ligera también debe quedar a la
        // vista: dos pistas de pausa en total (smart + speedtest).
        teclear(master, b"\r"); // Enter: el operador devuelve el menú tras smart
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"\x1b"); // MEDIO → experto
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"1"); // GROUP · PASADAS
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"6"); // LAUNCH · speedtest
        std::thread::sleep(Duration::from_millis(600));
        drain(master, &mut out);
        teclear(master, b"\r"); // Enter: ejecutar
        std::thread::sleep(Duration::from_millis(600));
        drain(master, &mut out);
        teclear(master, b"\r"); // first sector: default 0
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"\r"); // last sector: default total (64 KiB = rápido)
        let pista = b"return to the menu";
        let mut pausas = 0usize;
        // Presupuesto propio: t0 ya gastó el suyo en el bootstrap y el smart.
        let t_speed = Instant::now();
        while t_speed.elapsed() < Duration::from_secs(15) {
            drain(master, &mut out);
            pausas = out.windows(pista.len()).filter(|w| w == pista).count();
            if pausas >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            pausas >= 2,
            "el resumen de la speedtest debía quedarse visible con su propia pausa: {}",
            String::from_utf8_lossy(&out)
        );
        teclear(master, b"\r"); // Enter tras la speedtest
        std::thread::sleep(Duration::from_millis(500));
        drain(master, &mut out);
        teclear(master, b"q");
        let st = esperar_hijo(&mut child, master, 10);
        limpiar(master, slave);
        assert_eq!(st.map(|s| s.code()), Some(Some(0)), "salida limpia tras el visor");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "smoke PTY (T27): ESC en plena pasada deja checkpoint en <60 s"]
fn esc_en_plena_pasada_deja_checkpoint() {
    let dir = dir_de("esc");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // 8 MiB: regenerar con fsync por sector dura lo suficiente para que el
    // ESC caiga en plena pasada en cualquier máquina razonable.
    let imagen = vec![0xA5u8; 8 * 1024 * 1024];
    std::fs::write(dir.join("img.raw"), &imagen).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");
    let estado = log.join("DISK1.state");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let t0 = Instant::now();
        let mut child = lanzar(
            master,
            slave,
            &[
                "menu",
                img.to_str().unwrap(),
                "--sync",
                "sector",
                "--log-dir",
                log.to_str().unwrap(),
            ],
            &[],
        );
        // Drenaje continuo: el panel vivo reescribe el frame a cada refresco
        // y, si nadie consume el master, el búfer de salida del PTY se llena
        // y el hijo se bloquea pintando.
        let out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let drainer = {
            let (out, stop) = (out.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drain(master, &mut out.lock().unwrap());
                    thread::sleep(Duration::from_millis(30));
                }
                drain(master, &mut out.lock().unwrap());
            })
        };
        // Coreografía real del menú vivo (capturada en el propio smoke):
        // 3 = regenerar rango ⇒ panel LAUNCH con lo que SÍ se aplica; Enter
        // lo ejecuta; el gate de medio sin confirmar pregunta (y/N) antes
        // de arrancar; el rango por defecto es el mapa completo (los Enter
        // extra son inocuos dentro del panel en marcha).
        teclear(master, b"3");
        std::thread::sleep(Duration::from_millis(500));
        teclear(master, b"\r");
        std::thread::sleep(Duration::from_millis(500));
        teclear(master, b"y\r");
        std::thread::sleep(Duration::from_millis(400));
        teclear(master, b"\r");
        std::thread::sleep(Duration::from_millis(300));
        teclear(master, b"\r");

        // la pasada corre en el panel vivo; el ESC debe llegar en plena pasada
        thread::sleep(Duration::from_millis(1500));
        teclear(master, b"\x1b"); // ESC ⇒ abortar con checkpoint garantizado

        let mut visto_checkpoint = false;
        while t0.elapsed() < Duration::from_secs(45) {
            if estado.exists() {
                visto_checkpoint = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        // 'q' sale desde CUALQUIER pantalla de la máquina (barra [q]uit):
        // el checkpoint de la pasada abortada queda en disco intacto. El
        // primero puede gastarse en el propio panel (doble detener inocuo);
        // el segundo ya cae sobre el cierre.
        thread::sleep(Duration::from_millis(1200));
        teclear(master, b"q");
        thread::sleep(Duration::from_millis(600));
        teclear(master, b"q");
        stop.store(true, Ordering::Relaxed);
        drainer.join().ok();
        let st = esperar_hijo(&mut child, master, 20);
        limpiar(master, slave);
        let out = out.lock().unwrap().clone();

        assert!(visto_checkpoint, "ESC no dejó checkpoint: {}", String::from_utf8_lossy(&out));
        // Fix del ratón (campo A1 2026-12-03): la bajada del panel a plano
        // suelta el tracking ANTES de imprimir las notas. Si no lo soltara,
        // el único ?1000l sería el del cierre, tardío.
        let deja_raton = encontrar(&out, b"\x1b[?1000l");
        let nota_plana = encontrar(&out, b"PASS ABORTED");
        assert!(
            nota_plana.is_some()
                && deja_raton.is_some()
                && deja_raton.unwrap() < nota_plana.unwrap(),
            "el panel debió soltar el ratón (1000l) antes de las notas planas: {}",
            String::from_utf8_lossy(&out)
        );
        assert!(
            st.is_some(),
            "el menú vivo no cerró tras la pausa: {}",
            String::from_utf8_lossy(&out[out.len().saturating_sub(4000)..])
        );
        assert_eq!(st.unwrap().code(), Some(0), "salir del menú vivo es un 0 limpio");

        // La promesa (RF-6): el checkpoint existe y es FRESICO — escrito en
        // los primeros 60 s desde el arranque de la pasada, no al cerrar.
        let modificado = std::fs::metadata(&estado).unwrap().modified().unwrap();
        let age = modificado
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let ahora = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            ahora - age <= 60 + 45,
            "checkpoint stale ({} s): la promesa es ≤60 s",
            ahora - age
        );
        // Y el sidecar del plan quirúrgico NO puede quedar rezagado: una
        // pasada continua lo retira al construir su plan.
        assert!(
            !log.join("DISK1.ranges").exists(),
            "el sidecar de tramos quedó rezagado tras un cierre limpio"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore = "smoke PTY (T35): resize en caliente repinta, degrada sin restos y recupera"]
fn el_resize_en_caliente_redibuja() {
    // El defecto del campo A7 (2026-12-04): el vivo solo repintaba al recibir
    // otra tecla; un resize a media pasada dejaba restos del frame y no
    // recuperaba al agrandar. RF-12 promete lo contrario, y este smoke la
    // cobra en las tres fases del hallazgo:
    //   1. LAUNCH bloqueado a la espera de Enter + resize ≥ mínimo ⇒ repinta
    //      SIN tecla alguna.
    //   2. en plena pasada + resize por debajo del mínimo ⇒ bajada limpia
    //      (ratón suelto, alt-screen abandonada, aviso RF-2) y progreso plano.
    //   3. agrandado en plena pasada ⇒ re-entrada a la alt-screen SIN tecla;
    //      y el CIERRE bloqueado tras un ESC también repinta al redimensionar.
    let dir = dir_de("resize");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // 12 MiB con fsync por sector: la pasada dura lo bastante para que el
    // resize caiga en plena pasada y el ESC también.
    std::fs::write(dir.join("img.raw"), vec![0xA5u8; 12 * 1024 * 1024]).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let mut child = lanzar(
            master,
            slave,
            &[
                "menu",
                img.to_str().unwrap(),
                "--sync",
                "sector",
                "--log-dir",
                log.to_str().unwrap(),
            ],
            &[],
        );
        let pid = child.id() as c_int;
        let out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let drainer = {
            let (out, stop) = (out.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drain(master, &mut out.lock().unwrap());
                    thread::sleep(Duration::from_millis(30));
                }
                drain(master, &mut out.lock().unwrap());
            })
        };
        let len_out = || out.lock().unwrap().len();
        let desde = |n: usize| out.lock().unwrap()[n..].to_vec();
        let contar = |needle: &[u8]| {
            let v = out.lock().unwrap().clone();
            v.windows(needle.len()).filter(|w| *w == needle).count()
        };

        // arranque vivo
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) {
            if encontrar(&out.lock().unwrap().clone(), b"\x1b[?1049h").is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            encontrar(&out.lock().unwrap().clone(), b"\x1b[?1049h").is_some(),
            "el smoke exige una sesión viva arrancada"
        );

        // ── fase 1: LAUNCH bloqueado esperando Enter; un resize repinta solo
        teclear(master, b"3"); // regenerar rango ⇒ pantalla LAUNCH
        thread::sleep(Duration::from_millis(800));
        let repintadas_1 = contar(b"\x1b[2J");
        assert!(repintadas_1 >= 1, "LAUNCH debía pintarse al abrirse");
        redimensionar(slave, pid, 90, 28);
        thread::sleep(Duration::from_millis(1200));
        assert!(
            contar(b"\x1b[2J") > repintadas_1,
            "RF-12: el resize debía repintar LAUNCH sin ninguna tecla"
        );

        // ejecutar la pasada (coreografía del smoke de checkpoint)
        teclear(master, b"\r");
        thread::sleep(Duration::from_millis(500));
        teclear(master, b"y\r"); // gate de medio sin confirmar
        thread::sleep(Duration::from_millis(400));
        teclear(master, b"\r"); // primer sector: default
        thread::sleep(Duration::from_millis(300));
        teclear(master, b"\r"); // último sector: default ⇒ panel en marcha
        thread::sleep(Duration::from_millis(1500));

        // ── fase 2: en plena pasada, por debajo del mínimo ⇒ bajada limpia
        let marca2 = len_out();
        redimensionar(slave, pid, 40, 10);
        thread::sleep(Duration::from_millis(1500));
        let cola2 = desde(marca2);
        let texto2 = String::from_utf8_lossy(&cola2).into_owned();
        let salida_alt = encontrar(&cola2, b"\x1b[?1049l");
        assert!(
            salida_alt.is_some(),
            "RF-12: bajo el mínimo la vista debió abandonar la alt-screen sin restos: {texto2}"
        );
        assert!(
            encontrar(&cola2, b"\x1b[?1000l").is_some(),
            "la bajada limpia también suelta el ratón (ritual del guard): {texto2}"
        );
        assert!(
            encontrar(&cola2, b"non-interactive or tiny terminal").is_some(),
            "RF-12 promete el aviso de degradación de RF-2 al bajar: {texto2}"
        );
        let desde_bajada = &cola2[salida_alt.unwrap()..];
        assert!(
            encontrar(desde_bajada, b"\x1b[?1049h").is_none(),
            "degradado en caliente está PROHIBIDO reentrar en la alt-screen: {texto2}"
        );
        assert!(
            encontrar(desde_bajada, b"%").is_some(),
            "la pasada debe seguir visible EN PLANO con su progreso: {texto2}"
        );
        assert!(child.try_wait().unwrap().is_none(), "la pasada no puede morir por un resize");

        // ── fase 3: agrandado en plena pasada ⇒ recupera el panel vivo SIN tecla
        let marca3 = len_out();
        redimensionar(slave, pid, 100, 30);
        thread::sleep(Duration::from_millis(1500));
        let texto3 = String::from_utf8_lossy(&desde(marca3)).into_owned();
        assert!(
            encontrar(&desde(marca3), b"\x1b[?1049h").is_some(),
            "RF-12: al volver el tamaño mínimo la vista debió recuperar el panel vivo sin tecla: {texto3}"
        );

        // ESC ⇒ cierre bloqueado a la espera de tecla; otro resize lo repinta
        teclear(master, b"\x1b");
        thread::sleep(Duration::from_millis(1500));
        let marca4 = len_out();
        let pintadas_4 = contar(b"\x1b[2J");
        redimensionar(slave, pid, 90, 28);
        thread::sleep(Duration::from_millis(1200));
        let texto4 = String::from_utf8_lossy(&desde(marca4)).into_owned();
        assert!(
            contar(b"\x1b[2J") > pintadas_4,
            "RF-12: el CIERRE bloqueado también debió repintarse al redimensionar: {texto4}"
        );

        teclear(master, b"q");
        thread::sleep(Duration::from_millis(600));
        teclear(master, b"q");
        stop.store(true, Ordering::Relaxed);
        drainer.join().ok();
        let st = esperar_hijo(&mut child, master, 20);
        limpiar(master, slave);
        assert!(st.is_some(), "el menú vivo no cerró tras el cierre: {texto4}");
        assert_eq!(st.unwrap().code(), Some(0), "salir del menú vivo es un 0 limpio");
        // el engine no sufrió el trayecto: ESC dejó su checkpoint en disco
        assert!(log.join("DISK1.state").exists(), "la pasada abortada debió dejar checkpoint");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore = "smoke PTY (T31): terminal caída ⇒ salida limpia, sin bucle ocupado"]
fn la_terminal_cerrada_saca_del_menu_sin_bucle_ocupado() {
    // El huérfano del 4 dic (PID 65857, 7 h 35 de CPU al 99,8 %) y los del
    // 3 dic probaron el defecto desde fuera: cerrada la parte master del
    // PTY, crossterm `read()` no devuelve evento NI error aprovechable y el
    // lazo vivo gira al 100 % para siempre. RF-13 promete lo contrario:
    // espera acotada con detección propia del fd y salida limpia (0).
    let dir = dir_de("muerta");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("img.raw"), vec![0x55u8; 512]).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let mut child = lanzar(
            master,
            slave,
            &["menu", img.to_str().unwrap(), "--log-dir", log.to_str().unwrap()],
            &[],
        );
        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(8) {
            drain(master, &mut out);
            if encontrar(&out, b"\x1b[?1049h").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            encontrar(&out, b"\x1b[?1049h").is_some(),
            "el smoke exige el menú vivo bloqueado esperando tecla"
        );
        // el estado exacto del huérfano: LAUNCH bloqueado esperando Enter tras
        // un resize en caliente (Event::Resize ya consumido por la sesión)
        teclear(master, b"3");
        std::thread::sleep(Duration::from_millis(600));
        redimensionar(slave, child.id() as c_int, 90, 28);
        std::thread::sleep(Duration::from_millis(400));

        // La terminal cae como en el harness que quedó huérfano: el master se
        // despeja primero (orden numérico de los fds al morir un proceso) y
        // después el slave. En este orden el kernel NO inyecta un EIO
        // aprovechable: el slave huérfano devuelve lecturas vacías y
        // crossterm `read()` entra en bucle ocupado. (Con el orden inverso el
        // EIO sí llega y la salida es limpia — el caso fácil.)
        close(master);
        close(slave);

        let mut st = None;
        let t1 = Instant::now();
        while t1.elapsed() < Duration::from_secs(12) {
            st = child.try_wait().expect("try_wait");
            if st.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if st.is_none() {
            // fase roja: no dejar un zombie girando (el defecto en su propio acto)
            child.kill().ok();
        }
        let st = st.expect(
            "RF-13: con la terminal caída regrow debe salir por sí solo, no clavarse en read()",
        );
        assert_eq!(st.code(), Some(0), "salir con la terminal caída es un 0 limpio");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore = "smoke PTY (T31): el par se desarma al morir un tenedor ⇒ sin bucle ocupado"]
fn la_caida_al_desarmar_el_pty_no_deja_el_binario_girando() {
    // El modo de muerte del huérfano real (4 dic): los últimos tenedores del
    // par PTY no cierran de forma ordenada por el dueño, sino que MURIEN con
    // sus fds abiertos (el harness del smoke que reventó). El kernel despeja
    // entonces el slave con lecturas vacías infinitas (POLLIN+POLLHUP,
    // read⇒0), que es exactamente el caso en el que crossterm 0.29 `try_read`
    // entra en bucle cerrado (Ok(0) sin break) y jamás nos devuelve el Err.
    // Aquí un `sleep` testigo retiene el par y se muere; regrow debe salir
    // solo por su propia detección del fd (RF-13), no quedar clavado.
    let dir = dir_de("desarme");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("img.raw"), vec![0x55u8; 512]).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let mut child = lanzar(
            master,
            slave,
            &["menu", img.to_str().unwrap(), "--log-dir", log.to_str().unwrap()],
            &[],
        );
        // testigo: retiene el par en fds propios y muere a los 3 s,
        // despejándolo en pleno desarme (master primero, orden numérico)
        let mut testigo = Command::new("/bin/sleep")
            .arg("3")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .pre_exec(move || {
                if dup2(master, 10) < 0 || dup2(slave, 11) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                close(master);
                close(slave);
                Ok(())
            })
            .spawn()
            .expect("el testigo del par");

        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(1) {
            drain(master, &mut out);
            if encontrar(&out, b"\x1b[?1049h").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            encontrar(&out, b"\x1b[?1049h").is_some(),
            "el smoke exige el menú vivo arrancado"
        );
        // la coreografía exacta del huérfano: LAUNCH bloqueado + resize
        teclear(master, b"3");
        std::thread::sleep(Duration::from_millis(400));
        redimensionar(slave, child.id() as c_int, 90, 28);
        std::thread::sleep(Duration::from_millis(300));

        // el padre suelta sus copias: a partir de aquí la vida del par depende
        // solo del testigo, que se muere sin cerrar nada
        close(master);
        close(slave);

        let mut st = None;
        let t1 = Instant::now();
        while t1.elapsed() < Duration::from_secs(15) {
            st = child.try_wait().expect("try_wait");
            if st.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        if st.is_none() {
            child.kill().ok(); // fase roja: el defecto no puede quedarse girando
        }
        testigo.kill().ok();
        testigo.wait().ok();
        let st = st.expect(
            "RF-13: desarmado el par por la muerte de un tenedor, regrow debe salir solo",
        );
        assert_eq!(st.code(), Some(0), "la salida por terminal caída es un 0 limpio");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore]
fn el_gate_declinado_se_anuncia_en_la_repintada() {
    // T41 (campo C 2026-12-04): «3 → Enter → yy» devolvía al menú sin una
    // sola palabra. La repintada viva (Clear(All)) borra cualquier impresión
    // suelta: el aviso debe viajar DENTRO del siguiente frame (línea ║).
    let dir = dir_de("gate");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let imagen = vec![0xA5u8; 64 * 1024];
    std::fs::write(dir.join("img.raw"), &imagen).unwrap();
    let img = dir.join("img.raw");
    let log = dir.join("glog");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let mut child = lanzar(
            master,
            slave,
            &["menu", img.to_str().unwrap(), "--log-dir", log.to_str().unwrap()],
            &[],
        );
        let out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let drainer = {
            let (out, stop) = (out.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drain(master, &mut out.lock().unwrap());
                    thread::sleep(Duration::from_millis(30));
                }
                drain(master, &mut out.lock().unwrap());
            })
        };
        // la trampa del campo: doble y (o autorepeat) ⇒ «yy» ⇒ el gate
        // estricto (paridad CLI) declina el lanzamiento
        teclear(master, b"3");
        std::thread::sleep(Duration::from_millis(500));
        teclear(master, b"\r");
        std::thread::sleep(Duration::from_millis(600));
        teclear(master, b"yy\r");

        // buscar el aviso DENTRO de un frame vivo tras el gate
        let mut en_frame = false;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(12) && !en_frame {
            let v = out.lock().unwrap().clone();
            if let Some(pos) = encontrar(&v, b"not confirmed") {
                // la línea que lo contiene debe ser una fila del frame (║…)
                let inicio = v[..pos].iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
                en_frame = v[inicio..].starts_with(b"\xe2\x95\x91");
            }
            thread::sleep(Duration::from_millis(100));
        }
        stop.store(true, Ordering::Relaxed);
        drainer.join().ok();
        let v = out.lock().unwrap().clone();
        assert!(
            encontrar(&v, b"Continue? (y/N)").is_some(),
            "el smoke exige haber llegado al gate: {}",
            String::from_utf8_lossy(&v)
        );
        assert!(
            en_frame,
            "el gate declinado debe anunciarse en el frame vivo: {}",
            String::from_utf8_lossy(&v)
        );
        // y el lanzamiento NO arrancó: sin prompt de sectores
        assert!(
            encontrar(&v, b"first sector").is_none(),
            "«yy» declina: la pasada no puede haber comenzado"
        );
        teclear(master, b"q");
        std::thread::sleep(Duration::from_millis(600));
        let st = esperar_hijo(&mut child, master, 15);
        limpiar(master, slave);
        assert_eq!(st.map(|s| s.code()), Some(Some(0)), "salida limpia tras el aviso");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore = "smoke PTY (T43): el menú vivo alcanza un islote de la página dos"]
fn el_menu_vivo_alcanza_un_islote_de_la_pagina_dos() {
    // Campo C 2026-12-04 con el mapa real de 941 islotes: en vivo el número
    // era UNA tecla (solo 1..9) y la lista no se recorría, así que los islotes
    // 23+ quedaban inalcanzables. Aquí: 40 islotes en una terminal de 30 filas
    // (23 filas de datos) — escribir «35» debe marcar la fila 35 y llevar la
    // lista a su página, y «p» debe traer la página uno de vuelta.
    let dir = dir_de("islotes-pty");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("img.raw");
    std::fs::write(&img, vec![0u8; 64 * 1024]).unwrap();
    // Fixture de daño: 40 tramos separados por tramos terminados (40 islotes,
    // ordenados por tamaño), en el formato propio con dominio en sectores.
    let txt = dir.join("danos.map.txt");
    let mut cuerpo = String::from("# domain: 131072 sectores de 512 B\n");
    let mut cur = 0u64;
    for i in 0..40u64 {
        let start = 100 + i * 2000;
        let len = 100 + i;
        if start > cur {
            cuerpo.push_str(&format!("{:x} {:x} +\n", cur, start - cur));
        }
        cuerpo.push_str(&format!("{:x} {:x} -\n", start, len));
        cur = start + len;
    }
    if cur < 131072 {
        cuerpo.push_str(&format!("{:x} {:x} +\n", cur, 131072 - cur));
    }
    std::fs::write(&txt, cuerpo).unwrap();
    // El sidecar se llama como lo llama la CLI: <imagen-destino>.map. El menú
    // NO recibe --map: así el smoke prueba además la herencia (T34).
    let mapa = dir.join("img.raw.map");
    // agujas UTF-8 (el byte string no admite escapes unicode): ■ de la fila 35
    // y el paginador con su punto medio
    const MARCA35: &str = "\u{25a0} 35.";
    // La página se anuncia con sus filas y su número («rows 1-18 of 40 ·
    // page 1/3»). Cuántas filas caben y en qué página cae la 35 lo decide la
    // altura de la terminal, así que la aguja es el anuncio, no su contenido.
    const PAGINA: &str = "of 40 \u{b7} page ";
    const FILA1: &str = "\u{25a1} 1. 78100..78239";
    let img_s = img.to_string_lossy().into_owned();
    let mapa_s = mapa.to_string_lossy().into_owned();
    let txt_s = txt.to_string_lossy().into_owned();
    let est = Command::new(env!("CARGO_BIN_EXE_regrow"))
        .args([
            "maps",
            "import",
            &txt_s,
            "--domain",
            "131072",
            "--out",
            &mapa_s,
        ])
        .status()
        .expect("import del fixture de islotes");
    assert!(est.success(), "el fixture de 40 islotes debe importar");
    unsafe {
        let (master, slave) = abrir_pty(120, 30);
        let mut child = lanzar(master, slave, &["menu", &img_s], &[]);
        let mut out: Vec<u8> = Vec::new();
        let t0 = Instant::now();
        // EXPERT → ISLOTES (9 → 7) con la lista ya paginada
        teclear(master, b"9");
        std::thread::sleep(Duration::from_millis(600));
        drain(master, &mut out);
        teclear(master, b"7");
        let mut visto_lista = false;
        while t0.elapsed() < Duration::from_secs(10) {
            drain(master, &mut out);
            let marco = ultimo_frame(&out);
            if encontrar(marco, b"40 islets").is_some()
                && encontrar(marco, PAGINA.as_bytes()).is_some()
                && encontrar(marco, b"mapfile that belongs to this target").is_some()
            {
                // el frame llega por trozos: la lista y su paginador tienen
                // que verse juntos, no por separado
                visto_lista = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            visto_lista && encontrar(&ultimo_frame(&out), PAGINA.as_bytes()).is_some(),
            "la lista heredada debe decir qué filas muestra: {}",
            String::from_utf8_lossy(&out)
        );
        // El número se escribe en la fila del prompt: 3 · 5 · Enter
        teclear(master, b"3");
        std::thread::sleep(Duration::from_millis(400));
        drain(master, &mut out);
        teclear(master, b"5");
        std::thread::sleep(Duration::from_millis(400));
        drain(master, &mut out);
        teclear(master, b"\r");
        let mut marcado_dos = false;
        while t0.elapsed() < Duration::from_secs(10) {
            drain(master, &mut out);
            let marco = ultimo_frame(&out);
            // si la página no hubiera saltado, la fila 35 no estaría en pantalla
            if encontrar(marco, MARCA35.as_bytes()).is_some()
                && encontrar(marco, PAGINA.as_bytes()).is_some()
            {
                marcado_dos = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            marcado_dos,
            "«35» debe marcar la fila 35 y mostrar su página: {}",
            String::from_utf8_lossy(&out)
        );
        // y la página uno vuelve con «p», con su ■ intacto en la dos
        // «p» y «n» se compran sobre el frame COMPLETO (su borde inferior ya
        // está escrito): el frame llega por trozos y un drain a ciegas leería a
        // medias la pantalla que se está pintando.
        let borde = "\u{255d}";
        teclear(master, b"p");
        let mut t_pag = Instant::now();
        let mut volvio = false;
        while t_pag.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(200));
            drain(master, &mut out);
            let marco = ultimo_frame(&out);
            if encontrar(marco, borde.as_bytes()).is_some()
                && encontrar(marco, FILA1.as_bytes()).is_some()
            {
                volvio = true;
                break;
            }
        }
        assert!(
            volvio,
            "«p» regresa a la página uno, que empieza por la fila 1: {}",
            String::from_utf8_lossy(&ultimo_frame(&out))
        );
        // «n» vuelve a la página de la marca; la Esc sale sin Enter y cierra limpio
        teclear(master, b"n");
        t_pag = Instant::now();
        let mut marcan = false;
        while t_pag.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(200));
            drain(master, &mut out);
            let marco = ultimo_frame(&out);
            if encontrar(marco, borde.as_bytes()).is_some()
                && encontrar(marco, MARCA35.as_bytes()).is_some()
                && encontrar(marco, PAGINA.as_bytes()).is_some()
            {
                marcan = true;
                break;
            }
        }
        assert!(
            marcan,
            "«n» vuelve a la página donde está la marca: {}",
            String::from_utf8_lossy(&ultimo_frame(&out))
        );
        // campo D: un número que la lista NO tiene no marca nada, no mueve la
        // página y tiene que decirse en pantalla (4 · 0 · 0 · 0 · Enter).
        teclear(master, b"4");
        std::thread::sleep(Duration::from_millis(350));
        drain(master, &mut out);
        teclear(master, b"000");
        std::thread::sleep(Duration::from_millis(350));
        drain(master, &mut out);
        teclear(master, b"\r");
        let t_num = Instant::now();
        let mut avisa = false;
        while t_num.elapsed() < Duration::from_secs(8) {
            drain(master, &mut out);
            let marco = ultimo_frame(&out);
            if encontrar(marco, b"no islet 4000").is_some()
                && encontrar(marco, borde.as_bytes()).is_some()
            {
                avisa = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        assert!(
            avisa && encontrar(&ultimo_frame(&out), MARCA35.as_bytes()).is_some(),
            "el tropiezo se dice y la lista no se mueve: {}",
            String::from_utf8_lossy(&ultimo_frame(&out))
        );
        teclear(master, b"\x1b"); // Esc: volver al EXPERT, sin Enter
        std::thread::sleep(Duration::from_millis(600));
        drain(master, &mut out);
        assert!(
            encontrar(&ultimo_frame(&out), b"EXPERT MENU").is_some(),
            "Esc debe sacar de ISLOTES sin Enter: {}",
            String::from_utf8_lossy(&out)
        );
        teclear(master, b"q");
        std::thread::sleep(Duration::from_millis(600));
        let st = esperar_hijo(&mut child, master, 15);
        limpiar(master, slave);
        assert_eq!(st.map(|s| s.code()), Some(Some(0)), "salida limpia tras el bisturí");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
#[ignore = "smoke PTY (campo D): «q» sale del menú vivo desde ISLOTES"]
fn el_menu_vivo_sale_de_islotes_con_q() {
    // Campo D (2026-12-04): la barra del objetivo promete «[o]bjective [q]uit»
    // en TODAS las pantallas. ISLOTES (y el anuncio de la ventana) descartaban
    // la salida: la pantalla se repintaba y el menú volvía a pedir una tecla.
    let dir = dir_de("islotes-qt");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("img.raw");
    std::fs::write(&img, vec![0u8; 32 * 1024]).unwrap();
    let txt = dir.join("danos.map.txt");
    std::fs::write(
        &txt,
        "# domain: 4096 sectores de 512 B\n0 64 +\n64 40 -\n160 40 +\n200 30 -\n260 40 +\n300 20 -\n320 3776 +\n",
    )
    .unwrap();
    let mapa = dir.join("img.raw.map");
    let img_s = img.to_string_lossy().into_owned();
    let mapa_s = mapa.to_string_lossy().into_owned();
    let txt_s = txt.to_string_lossy().into_owned();
    let est = Command::new(env!("CARGO_BIN_EXE_regrow"))
        .args(["maps", "import", &txt_s, "--domain", "4096", "--out", &mapa_s])
        .status()
        .expect("import del fixture de 3 islotes");
    assert!(est.success(), "el fixture de 3 islotes debe importar");
    unsafe {
        let (master, slave) = abrir_pty(100, 26);
        let mut child = lanzar(master, slave, &["menu", &img_s], &[]);
        let mut out: Vec<u8> = Vec::new();
        teclear(master, b"9"); // EXPERT
        std::thread::sleep(Duration::from_millis(600));
        drain(master, &mut out);
        teclear(master, b"7"); // ISLOTES
        let t0 = Instant::now();
        let mut lista = false;
        while t0.elapsed() < Duration::from_secs(10) {
            drain(master, &mut out);
            let marco = ultimo_frame(&out);
            if encontrar(marco, b"3 islets").is_some()
                && encontrar(marco, "\u{255d}".as_bytes()).is_some()
            {
                lista = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        assert!(
            lista,
            "ISLOTES tiene que pintarse con su lista: {}",
            String::from_utf8_lossy(&out)
        );
        teclear(master, b"q");
        std::thread::sleep(Duration::from_millis(400));
        let st = esperar_hijo(&mut child, master, 8);
        if st.is_none() {
            let _ = child.kill();
        }
        limpiar(master, slave);
        assert_eq!(
            st.map(|s| s.code()),
            Some(Some(0)),
            "«q» desde ISLOTES cierra el menú a la primera: {}",
            String::from_utf8_lossy(&ultimo_frame(&out))
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}


/// GPT mínimo y sano con el header primario podrido (CRC propio roto): hay
/// contraparte sana y `fix gpt` puede proyectar la reparación sin escribirla.
/// Construido con el crc32 de la casa para que el dictamen sea real.
fn disco_gpt_roto(sectores: usize) -> Vec<u8> {
    let mut d = vec![0u8; sectores * 512];
    d[510] = 0x55;
    d[511] = 0xAA;
    d[446 + 4] = 0xEE;
    let mk = |d: &mut Vec<u8>, my: u64, alt: u64, elba: u64| {
        let o = (my as usize) * 512;
        d[o..o + 8].copy_from_slice(b"EFI PART");
        d[o + 8..o + 12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        d[o + 12..o + 16].copy_from_slice(&92u32.to_le_bytes());
        d[o + 24..o + 32].copy_from_slice(&my.to_le_bytes());
        d[o + 32..o + 40].copy_from_slice(&alt.to_le_bytes());
        d[o + 40..o + 48].copy_from_slice(&(elba + 1).to_le_bytes());
        d[o + 48..o + 56].copy_from_slice(&alt.saturating_sub(1).to_le_bytes());
        d[o + 56..o + 72].copy_from_slice(&[0xAAu8; 16]);
        d[o + 72..o + 80].copy_from_slice(&elba.to_le_bytes());
        d[o + 80..o + 84].copy_from_slice(&128u32.to_le_bytes());
        d[o + 84..o + 88].copy_from_slice(&128u32.to_le_bytes());
        let arr = regrow::mapfile::crc32(&d[(elba as usize) * 512..(elba as usize) * 512 + 16384]);
        d[o + 88..o + 92].copy_from_slice(&arr.to_le_bytes());
        let hc = regrow::mapfile::crc32(&d[o..o + 92]);
        d[o + 16..o + 20].copy_from_slice(&hc.to_le_bytes());
    };
    mk(&mut d, 1, sectores as u64 - 1, 2);
    mk(&mut d, sectores as u64 - 1, 1, sectores as u64 - 33);
    d[512 + 24] ^= 0xFF; // podrido: el header primario cae por su propio CRC
    d
}

#[test]
#[ignore = "smoke PTY (T13, spec 008): EXPERT → Reparar GPT → ensayo sale limpio"]
fn el_menu_vivo_ensaya_una_reparacion_de_gpt_sin_escribir() {
    // El recorrido completo del menú vivo: EXPERT · ESTRUCTURAS · Reparar GPT ·
    // tecla `d` (ensayo) · Enter. El ensayo proyecta sector a sector y NO escribe
    // nada: ni toca el dominio ni deja sidecars ni manifiestos.
    let dir = dir_de("fix-pty");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sano = disco_gpt_roto(4096);
    let img = dir.join("disco.raw");
    std::fs::write(&img, &sano).unwrap();
    let logs = dir.join("logs");

    unsafe {
        let (master, slave) = abrir_pty(100, 30);
        let mut child = lanzar(
            master,
            slave,
            &["menu", img.to_str().unwrap(), "--log-dir", logs.to_str().unwrap()],
            &[],
        );
        let out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let drainer = {
            let (out, stop) = (out.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drain(master, &mut out.lock().unwrap());
                    thread::sleep(Duration::from_millis(30));
                }
                drain(master, &mut out.lock().unwrap());
            })
        };
        teclear(master, b"9"); // SIMPLE → EXPERT
        std::thread::sleep(Duration::from_millis(400));
        teclear(master, b"8"); // grupo ESTRUCTURAS
        std::thread::sleep(Duration::from_millis(400));
        teclear(master, b"1"); // Reparar GPT ⇒ panel de lanzamiento
        std::thread::sleep(Duration::from_millis(500));
        let panel = out.lock().unwrap().clone();
        assert!(
            encontrar(&panel, b"REPARAR").is_some(),
            "el panel anuncia su † palabra: {}",
            String::from_utf8_lossy(&panel)
        );
        teclear(master, b"d"); // ensayo: proyectar sin escribir
        std::thread::sleep(Duration::from_millis(400));
        teclear(master, b"\r"); // ejecutar el ensayo (sin palabra: no escribe)

        let mut proyectado = false;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(15) && !proyectado {
            let v = out.lock().unwrap().clone();
            proyectado = encontrar(&v, b"planned writes").is_some();
            thread::sleep(Duration::from_millis(100));
        }
        let v = out.lock().unwrap().clone();
        assert!(
            proyectado && encontrar(&v, b"sector 1").is_some(),
            "el ensayo debe mostrar su proyección sector a sector: {}",
            String::from_utf8_lossy(&v)
        );
        // el ensayo jamás pidió la palabra
        assert!(
            encontrar(&v, b"type REPAIR").is_none(),
            "un ensayo no puede pedir REPARAR: {}",
            String::from_utf8_lossy(&v)
        );
        teclear(master, b"\r"); // cerrar la pausa del resultado
        std::thread::sleep(Duration::from_millis(400));
        stop.store(true, Ordering::Relaxed);
        drainer.join().ok();
        teclear(master, b"q");
        std::thread::sleep(Duration::from_millis(400));
        let st = esperar_hijo(&mut child, master, 12);
        if st.is_none() {
            let _ = child.kill();
        }
        limpiar(master, slave);
        assert_eq!(st.map(|s| s.code()), Some(Some(0)), "ensayo y salida limpios");
    }
    // el ensayo no tocó el dominio ni dejó artefactos a su lado
    assert_eq!(std::fs::read(&img).unwrap(), sano, "el ensayo no escribió nada");
    let nombres: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !nombres.iter().any(|n| n.contains("fix-respaldo") || n.contains("fix-manifiesto")),
        "un ensayo no crea sidecar ni manifiesto: {nombres:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
