//! Menu core (spec 006): the decision model and the state machine, with no
//! feature gate and no crossterm — identical for the live interface and for
//! the degraded text menu. Nothing is drawn here: only decisions.

pub mod app;
pub mod model;
pub mod render_text;
