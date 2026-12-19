//! Unified patch view re-exported from `diffbrew_diff_ui`, plus the
//! repository-backed keyboard partial-staging GPUI tests.

pub use diffbrew_diff_ui::diff_view::*;

#[cfg(test)]
#[path = "diff_view_tests.rs"]
mod keyboard;
