//! Núcleo del menú (spec 006): modelo de decisiones y máquina de estados,
//! SIN feature y sin crossterm — idéntico para la interfaz viva y para el
//! menú de texto degradado. Aquí no se dibuja nada: solo se decide.

pub mod app;
pub mod model;
pub mod render_text;
