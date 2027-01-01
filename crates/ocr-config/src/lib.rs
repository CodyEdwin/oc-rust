//! Configuration, path discovery, permissions, agents and instructions for `ocr`.
//!
//! This crate has no async runtime or network dependency so it can be reused by
//! every other crate (including small tests) without pulling in weight.

pub mod agents;
pub mod config;
pub mod instructions;
pub mod jsonc;
pub mod paths;
pub mod permission;

pub use agents::{builtin_agents, canonical_tool_name, load_agents, resolve_agent, AgentDef, ALL_TOOLS};
pub use config::{load_config, Config, ConfigError, CustomModel, ProviderConfig, ProviderOptions};
pub use instructions::{discover_instructions, InstructionFile};
pub use paths::Paths;
pub use permission::{PermissionAction, PermissionConfig, PermissionRule};
