//! The Fabric node: one long-running process per machine and user that
//! holds the store, the job ledgers, the network endpoint and the control
//! socket the `fabric` CLI talks to (ADR 0016).
//!
//! Invariant: on any node, a job runs only while this node's ledger says
//! this node owns it at the epoch the run was planned under, and the only
//! way a job changes owner is a ledger record the core accepted: the
//! target's `MoveImported` for a cooperative move, or a `Stolen` written
//! behind `--force`. A departed copy is moved out of the job root and never
//! launched again. Everything that persists is written durably before
//! anything acts on it, so a `kill -9` at any point leaves state the next
//! command finishes or refuses with the command that resolves it.

mod agents;
pub use agents::agents_at_work;
mod audit;
mod authority;
pub use authority::unfinished_jobs;
mod authority_config;
mod backup;
mod batches;
mod capsule_pool;
mod capturer;
mod carry;
mod catchup;
mod changes;
mod checkpoint_consumer;
mod checkpoint_review;
pub mod clock;
mod control;
mod copies;
mod dispatch;
mod doctor;
pub mod durable;
pub mod error;
pub mod executor;
mod facade;
mod facts;
#[cfg(test)]
mod fake_tool;
mod faults;
mod gc;
mod handover;
pub mod harnesses;
mod invite;
mod job;
mod last_word;
mod launch;
mod ledger_file;
mod listeners;
mod local;
mod managed;
mod managed_ops;
mod managers;
mod model_gate;
pub mod node;
mod ops;
pub mod otel;
mod package;
pub mod paths;
mod placement;
mod prefetch;
mod psf;
mod recovery;
mod relink;
mod report;
mod runner;
pub use runner::approval::record as record_agent_decision;
pub mod secrets;
mod seed;
mod service;
pub mod sources;
pub mod ssh;
mod stamp;
mod stop;
pub use stop::{Left, clean_up_after_stop};
mod takeover;
pub mod tool_env;
mod transfer;
mod tunnel;
pub use tunnel::{end_left_ssh, ssh_machines};
