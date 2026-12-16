//! Domain types. Ports `src/vogt/core/`.
//!
//! Split into cohesive modules. This file re-exports them so existing
//! `crate::core::` paths are unchanged. Nothing here reads storage or
//! configuration.

pub mod cold_wake;
pub mod pool_dispatch;
pub mod session_economics;
pub mod usage_board;
pub mod watches;

mod clock;
mod entities;
mod ids;
mod principal;
mod session_message;
mod session_report;
mod triage;
mod workflow;

pub use clock::*;
pub use entities::*;
pub use ids::*;
pub use principal::*;
pub use session_message::*;
pub use session_report::*;
pub use triage::*;
pub use workflow::*;
