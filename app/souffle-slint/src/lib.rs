//! Shared generated UI for the app, its tests and native QA examples.
//! Include the generated tree once instead of recompiling it per executable.
#![deny(clippy::print_stderr)]
slint::include_modules!();

mod conversions;

pub mod compression_ui;

pub mod failures;

pub mod summary_jobs;
