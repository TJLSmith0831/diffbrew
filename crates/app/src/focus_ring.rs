//! Keyboard focus-ring wrapper re-exported from `diffbrew_ui`, plus the app
//! focus-ring sweep tests.

pub use diffbrew_ui::focus_ring::*;

#[cfg(test)]
pub(crate) mod sweep;
