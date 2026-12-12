//! Native Fluent 2 desktop application for Vogt, built on `thedancingdeveloper/fluent-gpui`.
//!
//! Strictly adheres to the `fluent-gpui` layering contract: all GPUI types come through
//! `fluent_core::gpui`, with zero direct `gpui` dependency.

pub mod client;
pub mod config;
pub mod models;
pub mod state;
pub mod ui;
