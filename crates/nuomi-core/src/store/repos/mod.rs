//! Repositories: all SQL lives here (parameterized only).

pub mod agent_auth_policies;
pub mod agent_profiles;
pub mod attachments;
pub mod change_log;
pub mod event_rollbacks;
pub mod events;
pub mod evolution_snapshots;
pub mod file_authorizations;
pub mod integrations;
pub mod journal;
pub mod mcp_servers;
pub mod memory;
pub mod memory_grants;
pub mod message_queue;
pub mod product_registry;
pub mod prompts;
pub mod proposals;
pub mod providers;
pub mod roles;
pub mod sandbox_tasks;
pub mod selfeval_temp_dirs;
pub mod session_btw_cli_handles;
pub mod session_cli_handles;
pub mod sessions;
pub mod settings;
pub mod steward;
pub mod tasks_runs;
pub mod teams;
pub mod user_preference_profiles;
pub mod whiteboard;
pub mod work_directories;
pub mod workspace_layout_snapshot;
pub mod workspace_open_state;
pub mod workspace_recent;
pub mod workspaces;

pub use agent_profiles::{count, delete, get, insert, list, update};
