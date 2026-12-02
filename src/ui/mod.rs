//! Capa de interfaz viva (feature `ui`): ÚNICA capa del binario que puede
//! depender de crossterm. El motor y todo lo demás siguen siendo std puro.
//!
//! Por ahora es un stub honesto: delega al menú de texto exactamente como
//! en 0.7.0 (spec 006 T1). Los siguientes bloques llenan las pantallas.

use std::process::ExitCode;

/// Punto de entrada del verbo `menu` cuando la capa está compilada.
/// La detección de capacidad (TTY, TERM, tamaño) y el render vivo llegan
/// en tareas posteriores; hoy delega sin cambiar el comportamiento.
pub fn menu_entry(o: &crate::CommonOpts) -> ExitCode {
    crate::menu::run(o)
}
