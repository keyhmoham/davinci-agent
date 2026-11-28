//! The Decision-First Agentic Engine runtime.
//!
//! The runtime is the agent; models are specialised cognitive services inside
//! it. See `docs/architecture.md` for the pipeline.

mod agents;
mod answer;
mod bootstrap;
pub mod brief;
mod bus;
mod dispatch;
pub mod economy;
mod engine;
mod executor;
pub mod facts;
mod implement;
mod mcp;
pub mod mcp_skill;
mod pipeline;
pub mod paging;
pub mod plandoc;
pub mod planner;
mod profiles;
mod project;
pub mod prompts;
pub mod quarantine;
mod recipes;
pub mod routines;
mod session;
mod shadow;
pub mod skills;
pub mod step_agent;
mod style;
mod syntax;
pub mod team;
mod trace;
mod validate;
mod verify;
mod workspace;

pub use bootstrap::build_engine;
pub use bus::EventBus;
pub use dispatch::{DispatchSnapshot, Dispatcher, PoolStat};
pub use engine::{ComponentHealth, Engine, EngineDeps, HealthReport, StatsReport};
