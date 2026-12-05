//! Terminal watch (T31, RF-13): crossterm must never read a dead fd.
//!
//! Once a PTY's master side closes (or an SSH drops), the terminal fd stays
//! "readable" forever: `read` returns 0 (or EIO) and crossterm's reader enters
//! a busy loop it never leaves — that is how the 2026 Dec 3rd and 4th orphans
//! burned hours of CPU (the `Err` our code waited for never arrives; upstream,
//! crossterm#793 is still open and its fix #1067 unpublished).
//!
//! The defense is a **relay with its own pseudo-terminal**: fd 0 becomes the
//! slave of a PTY of ours (it never dies while we hold its master); the real
//! terminal stays in a `dup` of ours; our pump (`next_step`) watches the real
//! fd with its own `poll(2)` and a bounded cadence, and forwards arriving
//! bytes by writing them to the relay's master. crossterm 0.29 builds its
//! reader over `tty_fd()` — fd 0 if it is a terminal, else `/dev/tty` — so the
//! relay must be a real PTY: with a plain pipe crossterm simply rejects it
//! (verified Dec 4th). The relay is a pipe shaped like a terminal.
//!
//! * **Death door**: when the real fd falls (POLLHUP/POLLERR/POLLNVAL rule even
//!   with POLLIN set — the orphan mode is POLLIN|POLLHUP with empty reads),
//!   `next_step` returns `Dead` and every live loop leaves as if on EOF:
//!   checkpoint intact and clean exit (RF-13).
//! * **Raw/cooked and size acting DIRECTLY on the real fd**: fd 0 is NEVER
//!   moved again after the relay is mounted. `raw_on`/`raw_off` apply and
//!   restore the real terminal's termios with `tui::ffi`'s machinery, and
//!   `size` runs `ioctl(TIOCGWINSZ)` on it (and mirrors the size to the slave
//!   so crossterm's `Event::Resize` payload stays honest).
//!   The reason is a Dec 4th finding, verified with probes: a `dup2` over fd 0
//!   (even momentary) **kills mio's kqueue registration** — POSIX: closing the
//!   fd destroys its kqueue registrations — and crossterm 0.29 stays blind
//!   forever (mio is its default source; the `use-dev-tty` path is not active).
//!   That is why the wrappers never move fd 0.
//!   The relay's slave is set to permanent raw with that same machinery (opaque
//!   termios buffer): it is a private terminal of ours never handed to the
//!   user.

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

/// Real terminal's fd (dup of what fd 0 was when the relay was mounted).
#[cfg(unix)]
static TTY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// Relay PTY's master: held open for the whole life of the process
/// (while it exists, its slave never dies).
#[cfg(unix)]
static RELAY_MASTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// Relay's slave (fd 0 is a dup of it; it is given back to fd 0 after every
/// raw-mode change).
#[cfg(unix)]
static RELAY_SLAVE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(unix)]
static INSTALADO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// ORIGINAL termios of the real terminal, captured on the session's first
/// `raw_on`: `raw_off` restores it as is (RF-7: the user's terminal returns
/// exactly as it was, without assuming which mode it was).
#[cfg(unix)]
static ORIG_TERMINIOS: std::sync::Mutex<Option<ffi::RawTermios>> = std::sync::Mutex::new(None);

/// Mounts the relay (idempotent, once per process). It must be called BEFORE
/// crossterm creates its event reader. If some base syscall failed, the session
/// goes on without a relay (honest degradation: the loops keep their usual
/// bounded poll, without death detection).
pub fn install() {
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

/// Reads the fd with its own poll and a bounded timeout. `None` = the fd died
/// (POLLHUP/POLLERR/POLLNVAL rule even with POLLIN — the orphan mode).
/// `Some(true)` = there is data. `Some(false)` = quiet (the cadence expired; an
/// EINTR signal counts as quiet, never as death nor as close).
#[cfg(unix)]
pub fn fd_alive(fd: c_int, ms: i32) -> Option<bool> {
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
enum Retry {
    Bytes,
    Nothing,
    Dead,
}

/// Moves the real terminal's available bytes to the relay's master. It is
/// called only when `fd_alive` said there is data, so the read cannot block;
/// crossterm reads them off the relay's slave, raw, intact.
#[cfg(unix)]
fn reenviar() -> Retry {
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
                return Retry::Dead; // relevo roto: como terminal caído
            }
            off += w as usize;
        }
        return Retry::Bytes;
    }
    if n == 0 {
        return Retry::Dead; // lectura vacía en un fd que se decía vivo
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(EINTR) => Retry::Nothing, // una señal cayó en medio: tick
        _ => Retry::Dead,         // EIO/EBADF/…: el fd está roto
    }
}

/// fd of the REAL terminal that termios and size act on: the relay's dup when
/// it is mounted; fd 0 while it is not.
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

/// Raw mode over the REAL terminal, acting DIRECTLY on its fd: fd 0 is never
/// moved (moving it would kill mio's kqueue registration — see the header).
/// The original termios is saved the first time so it can be given back
/// exactly (RF-7).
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

/// Back to the REAL terminal's ORIGINAL termios (RF-7 / plain sections).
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

/// The terminal's real size (never the relay's). Mirrors the size to the slave
/// so crossterm's `Event::Resize` payload is the real one too.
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

/// Result of one bounded step of live waiting.
#[derive(Debug)]
pub enum Pump {
    /// A real key/resize event, already inside crossterm's queue.
    Event(crossterm::event::Event),
    /// No event yet, but the real fd is alive: a bounded tick passed.
    Live,
    /// The real fd died: every live loop must leave like on EOF (RF-13).
    Dead,
}

#[cfg(unix)]
fn cadence_ms(cadencia: Duration) -> i32 {
    cadencia.as_millis().min((i32::MAX - 1) as u128) as i32
}

/// One step of the live wait, ALWAYS bounded (RF-13): if crossterm already has
/// an event (internal queue, signal, forwarded bytes) it delivers it; if not, it
/// watches the real fd with its own poll and forwards whatever arrives; if the
/// fd died, `Dead` — never a blind `read()` over a dead fd.
pub fn next_step(cadencia: Duration) -> Pump {
    use crossterm::event;
    loop {
        // 1) drenar lo que ya existe: la cola del parser, señales del hook o
        //    bytes recién reenviados. poll(0) no puede bloquear nunca.
        if event::poll(Duration::ZERO).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                return Pump::Event(ev);
            }
        }
        // 2) con relevo: la decisión sobre el fd real es nuestra y acotada.
        #[cfg(unix)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            if INSTALADO.load(SeqCst) {
                return match fd_alive(TTY_FD.load(SeqCst), cadence_ms(cadencia)) {
                    None => Pump::Dead,
                    Some(true) => match reenviar() {
                        // los bytes viajan al relevo y se drenan ya
                        Retry::Bytes => continue,
                        Retry::Nothing => Pump::Live,
                        Retry::Dead => Pump::Dead,
                    },
                    Some(false) => Pump::Live,
                };
            }
        }
        // 3) sin relevo (no-unix o relevo fallido): poll de crossterm con
        //    timeout — sigue siendo acotado, aunque no detecte la muerte.
        if event::poll(cadencia).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                return Pump::Event(ev);
            }
        }
        return Pump::Live;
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
            fd_alive(r, 20),
            Some(false),
            "un conducto quieto no es un terminal muerto"
        );
        // conducto con datos: un byte escrito ⇒ Some(true)
        assert_eq!(unsafe { write(w, b"x".as_ptr() as *const c_void, 1) }, 1);
        assert_eq!(fd_alive(r, 500), Some(true), "un byte escrito debe contar como dato");
        // huérfano exacto: escritor cerrado con datos pendientes ⇒ POLLIN|POLLHUP
        // ⇒ la MUERTE manda aunque el byte esté (es el modo del PID 65857)
        unsafe { close(w) };
        assert_eq!(fd_alive(r, 300), None, "el POLLHUP gana sobre el POLLIN pendiente");
        unsafe { close(r) };
        // huérfano sin datos: POLLHUP seco ⇒ None en cuanto se entera
        let (r2, w2) = conducto();
        unsafe { close(w2) };
        assert_eq!(fd_alive(r2, 300), None, "un conducto sin escritor está muerto");
        unsafe { close(r2) };
    }

    #[test]
    fn el_relevo_entrega_teclas_y_la_vigia_anda_sola() {
        // terminal sintética: un conducto. fd 0 := terminal sintética; al
        // montar el relevo, fd 0 pasa al slave del PTY propio y la sintética
        // queda en el dup que vigila la bomba.
        let (tt, tw) = conducto();
        assert_ne!(unsafe { dup2(tt, 0) }, -1, "fd 0 debe ser la terminal sintética");
        install();
        assert!(INSTALADO.load(std::sync::atomic::Ordering::SeqCst), "relevo montado");

        // una tecla entra por la terminal sintética y sale como evento
        // crossterm. En runners CI el PRIMER poll puede vencer antes de que
        // el Poll recién montado vea el byte (hallazgo ubuntu CI 2026-12-04:
        // devolvía Vivo): se tolera Vivo reintentando con el mismo deadline
        // de la tecla 'z' de abajo; la ceguera real sigue fallando.
        assert_eq!(unsafe { write(tw, b"q".as_ptr() as *const c_void, 1) }, 1);
        let t0 = Instant::now();
        loop {
            match next_step(Duration::from_millis(100)) {
                Pump::Event(crossterm::event::Event::Key(k)) => {
                    assert!(
                        matches!(k.code, crossterm::event::KeyCode::Char('q')),
                        "la tecla debe viajar por el relevo"
                    );
                    break;
                }
                Pump::Live => {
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
            match next_step(Duration::from_millis(100)) {
                Pump::Event(crossterm::event::Event::Key(k)) => {
                    assert!(
                        matches!(k.code, crossterm::event::KeyCode::Char('z')),
                        "el relevo debe seguir entregando tras los wrappers de modo"
                    );
                    break;
                }
                Pump::Live => {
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
            matches!(next_step(Duration::from_millis(100)), Pump::Dead),
            "la muerte del fd debe devolverse, no girar sobre él"
        );
        assert!(t0.elapsed() < Duration::from_secs(4), "la decisión debe estar acotada");
    }
}
