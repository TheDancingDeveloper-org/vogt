//! Use-cases. Ports `src/vogt/application/`.
//!
//! `context`, `writes` and `resolve` are the seams every later service uses.
//! `instance` is the bootstrap use-case.

pub mod brief;
pub mod ci_watch;
pub mod collect;
pub mod context;
pub mod contracts;
pub mod coverage;
pub mod delivery_state;
pub mod deployed;
pub mod dispatch;
#[cfg(test)]
mod dispatch_test;
#[cfg(test)]
mod disposition;
pub mod drift;
#[cfg(test)]
mod forge_standin;
pub mod forge_transport;
pub mod git_signals;
pub mod git_story;
pub mod grants;
pub mod instance;
pub mod lean;
pub mod memo;
#[cfg(test)]
mod memo_test;
pub mod models;
pub mod observations;
pub mod place;
pub mod projects;
pub mod resolve;
pub mod services;
pub mod session_blocked;
pub mod session_changes;
pub mod session_commit;
pub mod session_digest;
pub mod session_economics;
pub mod session_messages;
pub mod session_reads;
pub mod session_report;
pub mod session_work;
pub mod suppressions;
pub mod taxonomy;
pub mod triage;
pub mod triage_harness;
pub mod triage_live;
pub mod typed;
pub(crate) mod unchanged;
pub mod upstream;
pub mod usage;
pub mod views;
pub mod work_land;
#[cfg(test)]
mod work_land_test;
#[cfg(test)]
mod workspace_disk_test;
pub mod workspaces;
pub mod writes;
#[cfg(test)]
mod writes_test;
