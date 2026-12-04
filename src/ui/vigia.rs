//! Vigía del terminal (T31, RF-13): crossterm jamás debe leer un fd muerto.
//!
//! Cerrada la parte master de un PTY (o caído un SSH), el fd del terminal
//! queda «leyente» para siempre: `read` devuelve 0 (o EIO) y el lector de
//! crossterm entra en un bucle ocupado del que nunca sale — así quedaron los
//! huérfanos que quemaron horas de CPU el 3 y el 4 dic de 2026 (el `Err` que
//! nuestro código esperaba jamás llega; aguas arriba, crossterm#793 sigue
//! abierto y su fix #1067 sin publicar).
//!
//! La defensa es un **relevo con pseudo-terminal propio**: fd 0 pasa a ser
//! el slave de un PTY nuestro (jamás muere mientras sostengamos su master);
//! el terminal real queda en un `dup` propio; nuestra bomba (`siguiente`)
//! vigila el fd real con `poll(2)` propio y cadencia acotada, y reenvía los
//! bytes que llegan escribiéndolos al master del relevo. crossterm 0.29 crea
//! su lector sobre `tty_fd()` — fd 0 si es terminal, si no `/dev/tty` — así
//! que el relevo tiene que ser un PTY de verdad: con un pipe normal crossterm
//! simplemente lo rechazaría (verificado el 4 dic). El relevo es un pipe con
//! forma de terminal.
//!
//! * **Puerta de la muerte**: cuando el fd real cae (POLLHUP/POLLERR/POLLNVAL
//!   mandan aunque POLLIN esté puesto — el modo huérfano es POLLIN|POLLHUP
//!   con lecturas vacías), `siguiente` devuelve `Muerta` y cada lazo vivo
//!   sale como con EOF: checkpoint intacto y salida limpia (RF-13).
//! * **Raw/cooked y tamaño actuando DIRECTO sobre el fd real**: el fd 0 JAMÁS
//!   se vuelve a mover tras montar el relevo. `raw_on`/`raw_off` aplican y
//!   restauran el termios del terminal real con la maquinaria de `tui::ffi`,
//!   y `size` hace `ioctl(TIOCGWINSZ)` sobre él (y espeja el tamaño al slave
//!   para que el payload de `Event::Resize` de crossterm siga siendo honesto).
//!   El motivo es un hallazgo del 4 dic, verificado con sondas: un `dup2`
//!   sobre fd 0 (aunque sea momentáneo) **mata la registro kqueue de mio**
//!   — POSIX: cerrar el fd destruye sus registros de kqueue — y crossterm
//!   0.29 se queda ciego para siempre (mio es su fuente por defecto; la vía
//!   `use-dev-tty` no está activa). Por eso los wrappers no mueven fd 0.
//!   El slave del relevo se pone en raw permanente con esa misma maquinaria
//!   (búfer termios opaco): es un terminal privado nuestro que jamás se
//!   entrega al usuario.

use std::io;
use std::time::Duration;

#[cfg(unix)]
use crate::tui::ffi;
#[cfg(unix)]
use std::os::raw::{c_char, c_int, c_void};

// Syscalls propias del relevo (lo común — poll/read/termios — viaja por
// `tui::ffi`, para no redeclarar firmas). `pipe` solo lo usan los tests.
#[cfg(unix)]
extern "C" {
    fn dup(fd: c_int) -> c_int;
    fn dup2(src: c_int, dst: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname(fd: c_int) -> *const c_char;
}

// O_RDWR | O_NOCTTY: mismos valores en macOS y Linux; TCSANOW también.
#[cfg(unix)]
const O_RDWR_NOCTTY: c_int = 0o2 | 0o400;
#[cfg(unix)]
const TCSANOW: c_int = 0;
// poll(2): mismos valores en macOS y Linux.
const POLLIN: i16 = 0x0001;
const POLLERR: i16 = 0x0008;
const POLLHUP: i16 = 0x0010;
const POLLNVAL: i16 = 0x0020;
// EINTR: mismo número en macOS y Linux.
const EINTR: i32 = 4;

/// fd del terminal real (dup de lo que era fd 0 al montar el relevo).
#[cfg(unix)]
static TTY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// master del PTY de relevo: lo sostenemos abierto toda la vida del proceso
/// (mientras exista, su slave nunca muere).
#[cfg(unix)]
static RELAY_MASTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// slave del relevo (fd 0 es un dup de este; se devuelve a fd 0 tras cada
/// cambio de modo raw).
#[cfg(unix)]
static RELAY_SLAVE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(unix)]
static INSTALADO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Termios ORIGINAL del terminal real, capturado en el primer `raw_on` de la
/// sesión: `raw_off` lo restaura tal cual (RF-7: la terminal del usuario
/// vuelve exacta a como estaba, sin asumir qué modo era).
#[cfg(unix)]
static ORIG_TERMINIOS: std::sync::Mutex<Option<ffi::RawTermios>> = std::sync::Mutex::new(None);

/// Monta el relevo (idempotente, una vez por proceso). Debe llamarse ANTES
/// de que crossterm cree su lector de eventos. Si alguna syscall base
/// fallara, la sesión sigue sin relevo (degradación honesta: los lazos
/// conservan su poll acotado de siempre, sin detección de muerte).
pub fn instalar() {
    #[cfg(unix)]
    {
        use std::os::unix::io::IntoRawFd;
        use std::sync::atomic::Ordering::SeqCst;
        if INSTALADO.swap(true, SeqCst) {
            return;
        }
        let tty = unsafe { dup(0) };
        if tty < 0 {
            INSTALADO.store(false, SeqCst);
            return;
        }
        let master = unsafe { posix_openpt(O_RDWR_NOCTTY) };
        if master < 0 || unsafe { grantpt(master) } != 0 || unsafe { unlockpt(master) } != 0
        {
            unsafe { close(tty) };
            if master >= 0 {
                unsafe { close(master) };
            }
            INSTALADO.store(false, SeqCst);
            return;
        }
        let nombre = unsafe { ptsname(master) };
        if nombre.is_null() {
            unsafe { close(master); close(tty) };
            INSTALADO.store(false, SeqCst);
            return;
        }
        let nombre = unsafe { std::ffi::CStr::from_ptr(nombre) }.to_string_lossy().into_owned();
        let slave = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&nombre)
        {
            Ok(f) => f.into_raw_fd(),
            Err(_) => {
                unsafe { close(master); close(tty) };
                INSTALADO.store(false, SeqCst);
                return;
            }
        };
        // El slave del relevo vive en raw permanente: es un terminal privado
        // nuestro; el búfer termios opaco de `tui::ffi` evita asumir layouts.
        unsafe {
            let mut t = ffi::RawTermios { w: [0; 32] };
            if ffi::tcgetattr(slave, &mut t) == 0 {
                let mut raw = t;
                ffi::cfmakeraw(&mut raw);
                ffi::tcsetattr(slave, TCSANOW, &raw);
            }
        }
        // El slave nace con el tamaño REAL copiado (sys/termios.h): así el
        // `Event::Resize` de crossterm y cualquier lectura del relevo ven
        // ventana honesta desde el primer trazo.
        unsafe {
            let mut ws = ffi::WinSize {
                rows: 0,
                cols: 0,
                xpixels: 0,
                ypixels: 0,
            };
            if ffi::ioctl(tty, crate::tui::TIOCGWINSZ, &mut ws as *mut _ as *mut c_void) == 0
                && (ws.rows > 0 || ws.cols > 0)
            {
                ffi::ioctl(
                    slave,
                    crate::tui::TIOCSWINSZ,
                    &ws as *const _ as *mut c_void,
                );
            }
        }
        if unsafe { dup2(slave, 0) } < 0 {
            unsafe { close(slave); close(master); close(tty) };
            INSTALADO.store(false, SeqCst);
            return;
        }
        TTY_FD.store(tty, SeqCst);
        RELAY_MASTER.store(master, SeqCst);
        RELAY_SLAVE.store(slave, SeqCst);
    }
}

/// Lee el fd con poll propio y timeout acotado. `None` = el fd murió
/// (POLLHUP/POLLERR/POLLNVAL mandan aunque POLLIN esté — el modo huérfano).
/// `Some(true)` = hay datos. `Some(false)` = quieto (la cadencia venció; una
/// señal EINTR cuenta como quieto, jamás como muerte ni como cierre).
#[cfg(unix)]
pub fn fd_viva(fd: c_int, ms: i32) -> Option<bool> {
    let mut pfd = ffi::PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    let n = unsafe { ffi::poll(&mut pfd, 1, ms) };
    if n < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(EINTR) {
            return Some(false);
        }
        return None;
    }
    if n == 0 {
        return Some(false);
    }
    if pfd.revents & (POLLHUP | POLLERR | POLLNVAL) != 0 {
        return None;
    }
    if pfd.revents & POLLIN != 0 {
        return Some(true);
    }
    Some(false)
}

#[cfg(unix)]
enum Reenvio {
    Bytes,
    Nada,
    Muerta,
}

/// Mueve los bytes disponibles del terminal real al master del relevo. Se
/// llama solo cuando `fd_viva` dijo que hay datos, así que la lectura no
/// puede bloquear; por el slave del relevo lee crossterm, en raw, intactos.
#[cfg(unix)]
fn reenviar() -> Reenvio {
    use std::sync::atomic::Ordering::SeqCst;
    let mut buf = [0u8; 64];
    let n = unsafe { ffi::read(TTY_FD.load(SeqCst), buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if n > 0 {
        let mut off = 0usize;
        while off < n as usize {
            let w = unsafe {
                write(
                    RELAY_MASTER.load(SeqCst),
                    buf[off..].as_ptr() as *const c_void,
                    n as usize - off,
                )
            };
            if w <= 0 {
                return Reenvio::Muerta; // relevo roto: como terminal caído
            }
            off += w as usize;
        }
        return Reenvio::Bytes;
    }
    if n == 0 {
        return Reenvio::Muerta; // lectura vacía en un fd que se decía vivo
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(EINTR) => Reenvio::Nada, // una señal cayó en medio: tick
        _ => Reenvio::Muerta,         // EIO/EBADF/…: el fd está roto
    }
}

/// fd del terminal REAL sobre el que actúan termios y tamaño: el dup del
/// relevo si está montado; fd 0 mientras no lo está.
#[cfg(unix)]
fn fd_real() -> c_int {
    use std::sync::atomic::Ordering::SeqCst;
    if INSTALADO.load(SeqCst) {
        let f = TTY_FD.load(SeqCst);
        if f >= 0 {
            return f;
        }
    }
    0
}

/// Raw mode sobre el terminal REAL, actuando DIRECTO sobre su fd: fd 0 no se
/// mueve jamás (moverlo mataría la registro kqueue de mio — ver cabecera).
/// El termios original queda guardado la primera vez para poder devolverlo
/// exacto (RF-7).
pub fn raw_on() -> io::Result<()> {
    #[cfg(unix)]
    {
        let fd = fd_real();
        unsafe {
            let mut t = ffi::RawTermios { w: [0; 32] };
            if ffi::tcgetattr(fd, &mut t) != 0 {
                return Err(io::Error::last_os_error());
            }
            if let Ok(mut guard) = ORIG_TERMINIOS.lock() {
                if guard.is_none() {
                    *guard = Some(t);
                }
            }
            let mut raw = t;
            ffi::cfmakeraw(&mut raw);
            if ffi::tcsetattr(fd, TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // Honestidad sin TTY (RF-13), hallazgo CI Windows 2026-12-04:
        // crossterm declara el raw mode activo incluso con stdin redirigido
        // (en Unix termios lo rechaza solo). El guard no debe creérselo.
        extern "C" {
            fn _isatty(fd: i32) -> i32;
        }
        if unsafe { _isatty(0) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "sin terminal: raw mode no aplica",
            ));
        }
        crossterm::terminal::enable_raw_mode()
    }
}

/// Vuelta al termios ORIGINAL del terminal REAL (RF-7 / secciones planas).
pub fn raw_off() -> io::Result<()> {
    #[cfg(unix)]
    {
        let original = match ORIG_TERMINIOS.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        };
        if let Some(t) = original {
            if unsafe { ffi::tcsetattr(fd_real(), TCSANOW, &t) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    crossterm::terminal::disable_raw_mode()
}

/// Tamaño real del terminal (jamás el del relevo). Espeja el tamaño al slave
/// para que el payload `Event::Resize` de crossterm también sea el real.
pub fn size() -> io::Result<(u16, u16)> {
    #[cfg(unix)]
    {
        let mut ws = ffi::WinSize {
            rows: 0,
            cols: 0,
            xpixels: 0,
            ypixels: 0,
        };
        if unsafe { ffi::ioctl(fd_real(), crate::tui::TIOCGWINSZ, &mut ws as *mut _ as *mut c_void) }
            != 0
        {
            return Err(io::Error::last_os_error());
        }
        #[cfg(unix)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            let slave = RELAY_SLAVE.load(SeqCst);
            if INSTALADO.load(SeqCst) && slave >= 0 {
                let mut cur = ffi::WinSize {
                    rows: 0,
                    cols: 0,
                    xpixels: 0,
                    ypixels: 0,
                };
                if unsafe {
                    ffi::ioctl(slave, crate::tui::TIOCGWINSZ, &mut cur as *mut _ as *mut c_void)
                } == 0
                    && (cur.rows, cur.cols) != (ws.rows, ws.cols)
                {
                    unsafe {
                        ffi::ioctl(
                            slave,
                            crate::tui::TIOCSWINSZ,
                            &ws as *const _ as *mut c_void,
                        );
                    }
                }
            }
        }
        Ok((ws.cols, ws.rows))
    }
    #[cfg(not(unix))]
    crossterm::terminal::size()
}

/// Resultado de un paso acotado de espera viva.
#[derive(Debug)]
pub enum Bomba {
    Evento(crossterm::event::Event),
    Vivo,
    Muerta,
}

#[cfg(unix)]
fn cadencia_ms(cadencia: Duration) -> i32 {
    cadencia.as_millis().min((i32::MAX - 1) as u128) as i32
}

/// Un paso de la espera viva, SIEMPRE acotado (RF-13): si crossterm ya tiene
/// evento (cola interna, señal, bytes reenviados) lo entrega; si no, vigila
/// el fd real con poll propio y reenvía lo que llegue; si el fd murió,
/// `Muerta` — jamás un `read()` ciego sobre un fd muerto.
pub fn siguiente(cadencia: Duration) -> Bomba {
    use crossterm::event;
    loop {
        // 1) drenar lo que ya existe: la cola del parser, señales del hook o
        //    bytes recién reenviados. poll(0) no puede bloquear nunca.
        if event::poll(Duration::ZERO).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                return Bomba::Evento(ev);
            }
        }
        // 2) con relevo: la decisión sobre el fd real es nuestra y acotada.
        #[cfg(unix)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            if INSTALADO.load(SeqCst) {
                return match fd_viva(TTY_FD.load(SeqCst), cadencia_ms(cadencia)) {
                    None => Bomba::Muerta,
                    Some(true) => match reenviar() {
                        // los bytes viajan al relevo y se drenan ya
                        Reenvio::Bytes => continue,
                        Reenvio::Nada => Bomba::Vivo,
                        Reenvio::Muerta => Bomba::Muerta,
                    },
                    Some(false) => Bomba::Vivo,
                };
            }
        }
        // 3) sin relevo (no-unix o relevo fallido): poll de crossterm con
        //    timeout — sigue siendo acotado, aunque no detecte la muerte.
        if event::poll(cadencia).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                return Bomba::Evento(ev);
            }
        }
        return Bomba::Vivo;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
    }

    fn conducto() -> (c_int, c_int) {
        let mut f = [0 as c_int; 2];
        assert_eq!(unsafe { pipe(f.as_mut_ptr()) }, 0, "el conducto debe abrirse");
        (f[0], f[1])
    }

    #[test]
    fn fd_viva_cuenta_lo_que_el_poll_sabe() {
        // conducto vivo y quieto: cadencia vencida ⇒ Some(false), jamás muerte
        let (r, w) = conducto();
        assert_eq!(
            fd_viva(r, 20),
            Some(false),
            "un conducto quieto no es un terminal muerto"
        );
        // conducto con datos: un byte escrito ⇒ Some(true)
        assert_eq!(unsafe { write(w, b"x".as_ptr() as *const c_void, 1) }, 1);
        assert_eq!(fd_viva(r, 500), Some(true), "un byte escrito debe contar como dato");
        // huérfano exacto: escritor cerrado con datos pendientes ⇒ POLLIN|POLLHUP
        // ⇒ la MUERTE manda aunque el byte esté (es el modo del PID 65857)
        unsafe { close(w) };
        assert_eq!(fd_viva(r, 300), None, "el POLLHUP gana sobre el POLLIN pendiente");
        unsafe { close(r) };
        // huérfano sin datos: POLLHUP seco ⇒ None en cuanto se entera
        let (r2, w2) = conducto();
        unsafe { close(w2) };
        assert_eq!(fd_viva(r2, 300), None, "un conducto sin escritor está muerto");
        unsafe { close(r2) };
    }

    #[test]
    fn el_relevo_entrega_teclas_y_la_vigia_anda_sola() {
        // terminal sintética: un conducto. fd 0 := terminal sintética; al
        // montar el relevo, fd 0 pasa al slave del PTY propio y la sintética
        // queda en el dup que vigila la bomba.
        let (tt, tw) = conducto();
        assert_ne!(unsafe { dup2(tt, 0) }, -1, "fd 0 debe ser la terminal sintética");
        instalar();
        assert!(INSTALADO.load(std::sync::atomic::Ordering::SeqCst), "relevo montado");

        // una tecla entra por la terminal sintética y sale como evento
        // crossterm. En runners CI el PRIMER poll puede vencer antes de que
        // el Poll recién montado vea el byte (hallazgo ubuntu CI 2026-12-04:
        // devolvía Vivo): se tolera Vivo reintentando con el mismo deadline
        // de la tecla 'z' de abajo; la ceguera real sigue fallando.
        assert_eq!(unsafe { write(tw, b"q".as_ptr() as *const c_void, 1) }, 1);
        let t0 = Instant::now();
        loop {
            match siguiente(Duration::from_millis(100)) {
                Bomba::Evento(crossterm::event::Event::Key(k)) => {
                    assert!(
                        matches!(k.code, crossterm::event::KeyCode::Char('q')),
                        "la tecla debe viajar por el relevo"
                    );
                    break;
                }
                Bomba::Vivo => {
                    assert!(
                        t0.elapsed() < Duration::from_secs(4),
                        "el relevo quedó ciego ante la primera tecla"
                    );
                }
                other => panic!("el relevo debía entregar la tecla, no {other:?}"),
            }
        }

        // REGRESIÓN T31 (4 dic, hallazgo con sondas): `raw_on`/`raw_off`/`size`
        // actúan DIRECTO sobre el fd real — un `dup2` momentáneo sobre fd 0
        // (cerrar su referencia) mata la registro kqueue de mio y crossterm
        // se queda ciego para siempre. Aquí: los tres se invocan con el
        // conducto (no es tty ⇒ fallo honesto, sin tocar nada) y el relevo
        // DEBE seguir entregando después de ellos. fd 0 jamás se movió: sigue
        // siendo un terminal (el slave del relevo).
        assert!(raw_on().is_err(), "un conducto no es terminal: raw_on debe fallar honesto");
        assert!(raw_off().is_ok(), "sin termios guardado, raw_off es pasamanos Ok");
        assert!(size().is_err(), "un conducto no tiene ventana: size debe fallar honesto");
        assert_eq!(unsafe { ffi::isatty(0) }, 1, "fd 0 debe seguir siendo el terminal del relevo");
        assert_eq!(unsafe { write(tw, b"z".as_ptr() as *const c_void, 1) }, 1);
        let t0 = Instant::now();
        loop {
            match siguiente(Duration::from_millis(100)) {
                Bomba::Evento(crossterm::event::Event::Key(k)) => {
                    assert!(
                        matches!(k.code, crossterm::event::KeyCode::Char('z')),
                        "el relevo debe seguir entregando tras los wrappers de modo"
                    );
                    break;
                }
                Bomba::Vivo => {
                    assert!(t0.elapsed() < Duration::from_secs(4), "el relevo quedó ciego: la registro murió");
                }
                other => panic!("el relevo debía seguir vivo, no {other:?}"),
            }
        }

        // la terminal sintética muere como los huérfanos: el escritor se va
        // sin cerrar de forma ordenada y la bomba debe decidir MUERTA,
        // acotado, sin dejarse girar sobre el fd leyente
        unsafe { close(tw) };
        let t0 = Instant::now();
        assert!(
            matches!(siguiente(Duration::from_millis(100)), Bomba::Muerta),
            "la muerte del fd debe devolverse, no girar sobre él"
        );
        assert!(t0.elapsed() < Duration::from_secs(4), "la decisión debe estar acotada");
    }
}
