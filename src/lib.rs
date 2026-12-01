#![allow(
    unknown_lints,
    clippy::collapsible_match,
    clippy::manual_checked_ops,
    clippy::unnecessary_sort_by,
    clippy::useless_conversion
)]
// The `swarm` tool's `json!` parameter schema is large; the default macro
// recursion limit (128) is exceeded once more properties are added.
#![recursion_limit = "256"]

//! Root `r3v_code` crate: the entrypoint + cli layer on top of the merged
//! crate stack (r3v_code-base -> r3v_code-app-core -> r3v_code-tui).
//!
//! All former workspace crates are merged into this single crate. The three
//! presentation layers (base, app-core, tui) are preserved as nested modules
//! with re-exports so `crate::<module>` paths resolve unchanged.

// Leaf crates that the three main layers depend on (no further re-exports needed).
pub mod r3v_code_agent_runtime;
pub mod r3v_code_ambient_types;
pub mod r3v_code_artifact;
pub mod r3v_code_auth_types;
#[cfg(feature = "azure-auth")]
pub mod r3v_code_azure_auth;
pub mod r3v_code_background_types;
pub mod r3v_code_batch_types;
// Canonical product identity. Declared here (it was previously an orphaned
// file, so nothing could import it and every surface kept its own literal).
pub mod r3v_code_brand;
pub mod r3v_code_build_meta;
pub mod r3v_code_build_support;
pub mod r3v_code_command_risk;
pub mod r3v_code_compaction_core;
pub mod r3v_code_config_types;
pub mod r3v_code_core;
pub mod r3v_code_decision_core;
#[cfg(feature = "embeddings")]
pub mod r3v_code_embedding;
pub mod r3v_code_fuzzy;
pub mod r3v_code_gateway_types;
pub mod r3v_code_github_star;
pub mod r3v_code_harness_api;
#[cfg(unix)]
pub mod r3v_code_harness_api_server;
pub mod r3v_code_import_core;
pub mod r3v_code_logging;
pub mod r3v_code_memory_types;
pub mod r3v_code_message_types;
pub mod r3v_code_muse;
pub mod r3v_code_notify_email;
pub mod r3v_code_overnight_core;
#[cfg(feature = "pdf")]
pub mod r3v_code_pdf;
pub mod r3v_code_plan;
pub mod r3v_code_productivity_core;
pub mod r3v_code_protocol;
pub mod r3v_code_provider_anthropic;
pub mod r3v_code_provider_anthropic_runtime;
pub mod r3v_code_provider_antigravity;
pub mod r3v_code_provider_antigravity_runtime;
pub mod r3v_code_provider_bedrock;
pub mod r3v_code_provider_claude_cli_runtime;
pub mod r3v_code_provider_copilot;
pub mod r3v_code_provider_copilot_runtime;
pub mod r3v_code_provider_core;
pub mod r3v_code_provider_cursor_runtime;
pub mod r3v_code_provider_doctor;
pub mod r3v_code_provider_env;
pub mod r3v_code_provider_gemini;
pub mod r3v_code_provider_gemini_runtime;
pub mod r3v_code_provider_metadata;
pub mod r3v_code_provider_muse;
pub mod r3v_code_provider_openai;
pub mod r3v_code_provider_openai_runtime;
pub mod r3v_code_provider_openrouter;
pub mod r3v_code_provider_openrouter_runtime;
pub mod r3v_code_render_core;
pub mod r3v_code_security_core;
pub mod r3v_code_selfdev_types;
pub mod r3v_code_session_types;
pub mod r3v_code_setup_hints;
pub mod r3v_code_side_panel_types;
pub mod r3v_code_storage;
pub mod r3v_code_swarm_core;
pub mod r3v_code_task_types;
pub mod r3v_code_telemetry_core;
pub mod r3v_code_terminal_image;
pub mod r3v_code_terminal_launch;
pub mod r3v_code_tool_core;
pub mod r3v_code_tool_types;
pub mod r3v_code_update_core;
pub mod r3v_code_usage_types;

// Foundation layer
pub mod r3v_code_base;
pub use r3v_code_base::*;

// Application core layer (re-exports r3v_code_base)
pub mod r3v_code_app_core;
pub use r3v_code_app_core::setup_hints;
pub use r3v_code_app_core::*;

// Presentation layer (re-exports r3v_code_app_core)
pub mod r3v_code_tui;
pub use r3v_code_tui::*;

// Re-export sub-crate public items at crate root for internal crate:: paths
pub use r3v_code_command_risk::{RiskAssessment, RiskLevel};
pub use r3v_code_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ServerFrame,
};
pub use r3v_code_memory_types::{MemoryEntry, MemoryStore};
pub use r3v_code_plan::{NodeMeta, PlanItem, VersionedPlan, summarize_plan_graph};
pub use r3v_code_provider_core::ModelRoute;
pub use r3v_code_provider_core::ResolvedCredential;
pub use r3v_code_provider_openrouter::{PinSource, ProviderPin};
pub use r3v_code_tui_account_picker::{
    AccountPickerCommand, AccountPickerItem, AccountPickerSummary, AccountProviderKind,
};
pub use r3v_code_tui_markdown::{
    bold_color, code_bg, code_fg, heading_color, heading_h1_color, heading_h2_color,
    heading_h3_color, html_fg, link_fg, math_fg, math_inline_fg, md_dim_color, text_color,
};
pub use r3v_code_tui_mermaid::DiagramInfo;
pub use r3v_code_tui_messages::{DisplayMessage, WrappedLineMap};
pub use r3v_code_tui_render::memory_tiles;
pub use r3v_code_tui_render::swarm_tiles;
pub use r3v_code_tui_style::color;
pub use r3v_code_tui_style::harmony;
pub use r3v_code_tui_style::palette;
pub use r3v_code_tui_workspace::{color_support, workspace_map};
// terminal macros are #[macro_export] at crate root via r3v_code_core::output_style

// TUI sub-crates (presentation layer leaves)
pub mod r3v_code_tui_account_picker;
pub mod r3v_code_tui_anim;
pub mod r3v_code_tui_core;
pub mod r3v_code_tui_markdown;
pub mod r3v_code_tui_mermaid;
pub mod r3v_code_tui_messages;
pub mod r3v_code_tui_permissions;
pub mod r3v_code_tui_render;
pub mod r3v_code_tui_session_picker;
pub mod r3v_code_tui_style;
pub mod r3v_code_tui_tool_display;
pub mod r3v_code_tui_usage_overlay;
pub mod r3v_code_tui_visual_debug;
pub mod r3v_code_tui_workspace;

// CLI + entrypoint layer
pub mod cli;

use anyhow::Result;

pub async fn run() -> Result<()> {
    cli::startup::run().await
}
