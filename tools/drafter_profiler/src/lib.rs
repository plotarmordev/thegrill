//! Exact drafter autopsy over DPRF v1 traces: rejection rank waterfall, entropy strata,
//! conditional survival, token classes, prompt-copy ceiling, sampled coupling, hardware
//! what-if pricing and cross-drafter compare. Zero external crates.

pub mod cli;
pub mod compare;
pub mod format;
pub mod hw;
pub mod io;
pub mod json_out;
pub mod passes;
pub mod render;
pub mod sam_shift;
pub mod sweep_m3;

pub use cli::run;
