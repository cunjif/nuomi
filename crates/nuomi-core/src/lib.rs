//! nuomi-core: the nuomi agent harness kernel.
//!
//! Module map (see AGENTS.md §3 and docs/adr/0001-rust-plugin-kernel.md):
//! - `domain`: entities + run state machine (single source of truth)
//! - `harness`: plugin kernel (plugin registry, context, event bus)
//! - `adapters`: external agent adapters (cli agents) as LlmProvider
//! - `providers`: provider clients + master-slave orchestration
//! - `sandbox`: pluggable code sandbox domain (ADR-0022): executor contract + task lifecycle
//! - `orchestrator`: role/team executors (pipeline, router, group chat, whiteboard)
//! - `services`: UI-M1 domain services (workspace sandbox, git, scheduler)
//! - `integrations`: outbound bots + telemetry sinks (bots-telemetry-m1)
//! - `store`: SQLite repositories + migrations runner
//! - `evolution`: self-evolution (trajectory aggregation, prompt versioning, research)

pub mod adapters;
pub mod domain;
pub mod error;
pub mod evolution;
pub mod exchange;
pub mod facade;
pub mod harness;
pub mod integrations;
pub mod lsp;
pub mod orchestrator;
pub mod plugins;
pub mod providers;
pub mod sandbox;
pub mod sdk;
pub mod services;
pub mod steward;
pub mod store;
pub mod tools;

pub use error::{CoreError, CoreResult};
