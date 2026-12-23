//! Out-of-kernel domain services for the UI M1 surfaces: sandboxed
//! workspace file access, whitelisted git subprocesses, scheduler.
//! Each service owns its own `thiserror` error type.

pub mod ai_commit_service;
pub mod authorization;
pub mod btw_settings;
pub mod capability_router;
pub mod codebase_memory_migrator;
pub mod conversation_service;
pub mod cross_workspace;
pub mod debug_event_publisher;
pub mod editor_qa;
pub mod git_service;
pub mod group_steering;
pub mod idle_proposal;
pub mod memory_grants;
pub mod nuomi_dir;
pub mod presets;
pub mod product_dir;
pub mod reference_pre_check;
pub mod role_binding;
pub mod role_director;
pub mod scheduler_service;
pub mod session_context;
pub mod shadow_team;
pub mod side_question;
pub mod single_role_materializer;
pub mod source_collector;
pub mod source_probe;
pub mod team_former;
pub mod team_runner;
pub mod terminal_manager;
pub mod workspace;
pub mod workspace_guard;
pub mod workspace_label;
pub mod workspace_layout;
pub mod workspace_migration;
pub mod workspace_open_set;
pub mod workspace_palette;
pub mod workspace_registry;
pub mod workspace_registry_v2;

pub use crate::store::repos::workspace_layout_snapshot::LayoutMode;
pub use ai_commit_service::{
    generate as ai_commit_generate, get_default_agent as ai_commit_get_default_agent,
    list_commit_agents as ai_commit_list_commit_agents,
    set_default_agent as ai_commit_set_default_agent, AiCommitError, AiCommitResult,
    CommitAgentOption, AI_COMMIT_DEFAULT_AGENT_KEY, AI_COMMIT_DIFF_LIMIT, AI_COMMIT_TIMEOUT_MS,
};
pub use btw_settings::{
    BtwSettings, DEFAULT_MAX_SNAPSHOT_TOKENS, DEFAULT_MAX_STEPS, DEFAULT_TIMEOUT_MS,
};
pub use capability_router::{
    cleanup_expired_temps, cleanup_temp, load_routing_rules, route, save_routing_rules,
    RouteOutcome, RouteRequest, RoutingError, RoutingRules, ROUTING_RULES_KEY,
};
pub use codebase_memory_migrator::{
    is_migrated, migrate as migrate_codebase_memory, MigrationError, MigrationResult,
};
pub use conversation_service::{
    compose_user_message, create_conversation, is_role_ready, name_agent_ref, resolve_agent,
    resolve_default_agent, resolve_participants, AgentRef, ResolvedAgent, DEFAULT_AGENT_KEY,
};
pub use cross_workspace::{
    CrossSearchOutcome, CrossSearchResultGroup, CrossWorkspaceError, CrossWorkspaceService,
    DiffResult, FileMatch, FileReference, MatchType,
};
pub use debug_event_publisher::{
    emit_env_fallback, emit_materialize_warnings, emit_materialized, emit_param_conflict,
    emit_provider_missing, emit_role_applied,
};
pub use editor_qa::{
    ask_editor_question, is_hidden_infrastructure_role, EditorQaAnswer, EditorQaError,
    EditorQaHistoryMessage, EditorQaSelection, EDITOR_QA_KIND, EDITOR_QA_ROLE_ID, EDITOR_QA_TAG,
};
pub use git_service::{
    create_worktree, merge_base_into_worktree, merge_worktree_into_base, recover_merges,
    remove_worktree, worktree_path, CommitInfo, GitError, GitService, MergeIntent, RecoveryItem,
    StageAOutcome, StageBResult, StatusEntry, WorktreeInfo, WorktreeMergeError, BRANCH_PREFIX,
    NUOMI_META_DIR, WORKTREES_DIR,
};
pub use idle_proposal::{
    backlog_prompt, evaluate as evaluate_idle_proposal, IdleCheckOutcome, IdleProposalConfig,
    DEFAULT_TIMEOUT_MINUTES as IDLE_DEFAULT_TIMEOUT_MINUTES, IDLE_BACKLOG_KEY, IDLE_COOLDOWN_KEY,
    IDLE_ENABLED_KEY, IDLE_TIMEOUT_KEY, MAX_BACKLOG_TASKS, SOURCE as IDLE_PROPOSAL_SOURCE,
};
pub use nuomi_dir::{
    codebase_memory_dir, ensure_nuomi_dir, products_dir, NuomiDirError, NUOMI_DIR_NAME,
};
pub use presets::{seed_builtin_roles, SeedReport, PRESET_ROLES};
pub use reference_pre_check::{
    check_provider_refs, check_role_refs, delete_and_nullify_provider_refs,
    delete_and_nullify_role_refs, detect_missing_provider, EntityRefs, MissingProviderHint,
};
pub use role_binding::{
    candidate_provider_ids, read_agent_profile_id, read_model_id, resolve as resolve_role_binding,
    resolve_agent_profile, BindingCatalog, BindingError, BindingSource, ProviderSkipReason,
    ResolvedBinding,
};
pub use role_director::{
    generate_role, get_role_director_binding, set_role_director_binding, GeneratedRoleDraft,
    RoleDirectorBinding, RoleDirectorBindingMode, RoleDirectorError,
};
pub use scheduler_service::{
    next_after, parse_schedule, CronExpr, FieldSet, ScheduleSpec, SchedulerError, SchedulerHandle,
    SchedulerRunner,
};
pub use session_context::{
    get_session_context_usage, optimize_session_prompt, SessionContextError, SessionContextSection,
    SessionContextUsage,
};
pub use shadow_team::{create_shadow_team, ShadowTeam};
pub use single_role_materializer::{
    materialize_single_role, materialize_single_role_read_only, RoleOverlay, SingleRoleContext,
};
pub use team_former::{
    draft_team_plan, form_team, form_team_from_plan, preview_team, FormedTeam, TeamPlan,
    TeamPlanDraft, TeamPlanDraftMember, TeamPlanMember,
};
pub use team_runner::{
    materialize, materialize_with_mode, run_team, MaterializedProviders, TeamRunOutcome,
};
pub use workspace::{FileEntry, WorkspaceError, WorkspaceService};
pub use workspace_guard::{canonicalize as guard_canonicalize, is_blacklisted, PathGuardError};
pub use workspace_label::{derive_label, WorkspaceLabel};
pub use workspace_layout::{LayoutError, RestoreOutcome, WorkspaceLayoutService};
pub use workspace_migration::{
    run_if_needed as run_workspace_migration, MigrationOrchestrationError, MigrationOutcome,
};
pub use workspace_open_set::{
    OpenSetError, OpenSetProvider, WorkspaceOpenSetService, MAX_OPEN_WORKSPACES,
};
pub use workspace_palette::{color_for, hash as palette_hash, ColorTag, PALETTE};
pub use workspace_registry::{
    RegistryError, RemoveResult as WorkspaceRemoveResult, WorkspaceEntryWithPresence,
    WorkspaceRegistry,
};
pub use workspace_registry_v2::{
    compat_roots, RegistryV2Error, RemoveDirectoryResult, WorkspaceRegistryV2, WorkspaceView,
};
