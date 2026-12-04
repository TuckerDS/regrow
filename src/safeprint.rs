//! Escritura tolerante (T31, RF-13): con la terminal caída el fd 1 murió con
//! ella; un `println!` normal entraría en pánico sobre un fd muerto (el
//! exit 101 que las sondas del 4 dic sacaron en plena pasada). Estas macros
//! escriben igual pero devuelven el error en vez de panicar: la nota
//! simplemente no llega, que es lo honesto — el registro completo ya vive en
//! el log del motor.
//!
//! Usarlas jamás en código que deba fallar ruidosamente (tests que capturan
//! stdout siguen con `println!` normal).

/// `println!` que jamás panic: ignora el fallo de escritura (terminal caída).
macro_rules! println_safe {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// `print!` que jamás panic: ignora el fallo de escritura.
macro_rules! print_safe {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout(), $($arg)*);
    }};
}

/// `eprintln!` que jamás panic: el fd 2 suele morir junto con el 1.
macro_rules! eprintln_safe {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}
