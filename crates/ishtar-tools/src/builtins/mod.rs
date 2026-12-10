//! Built-in tools (AGT-02 plan table): the twelve Phase 4 tools.
//!
//! Registration is not permission: every tool here still goes
//! through assignment (AGT-03 gate) and policy/approvals (AGT-05).
//! Approval-gated tools additionally check
//! `ToolContext::approval_granted` themselves so a direct in-process
//! call cannot bypass the approval layer.

pub mod artifact;
pub mod filesystem;
pub mod memory;
pub mod project;
pub mod shell;
pub mod skill;
pub mod task;
pub mod web;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ishtar_core::ports::{ArtifactCreator, MemoryPort, ProjectRepository, SkillRepository};
use serde_json::Value;
use uuid::Uuid;

use crate::registry::{RegistryError, ToolRegistry};
use ishtar_core::ports::{
    ApprovedMemoryWriter, Risk, TaskStatusPort, ToolDescriptor, WebFetcher, WebSearchProvider,
};

pub use memory::AuditedMemoryRemember;
pub use task::UnavailableTaskStatusPort;
pub use web::{
    DEFAULT_SEARXNG_TIMEOUT_MS, MAX_SEARXNG_RESPONSE_BYTES, MAX_SEARXNG_SNIPPET_CHARS,
    MAX_SEARXNG_TITLE_CHARS, MAX_SEARXNG_URL_CHARS, MAX_WEB_FETCH_BYTES, ReqwestWebFetcher,
    SearXNGWebSearchProvider, UnavailableWebSearchProvider, parse_searxng_timeout_ms,
    validate_public_url, web_search_provider_from_values,
};

/// Stable keys of the twelve built-in tools, in registry (key) order.
pub const BUILTIN_TOOL_KEYS: [&str; 12] = [
    "artifact.create",
    "artifact.list",
    "filesystem.read",
    "filesystem.write",
    "get_skill",
    "memory.remember",
    "memory.search",
    "project.read",
    "shell.exec",
    "task.status",
    "web.fetch",
    "web.search",
];

/// Dependencies the built-ins are wired from. Optional ports stay
/// registered but answer `tool_unavailable` until wired (e.g. memory
/// when the sidecar is absent, tasks until AGT-04).
#[derive(Clone)]
pub struct ToolDeps {
    pub artifacts: Option<Arc<dyn ArtifactCreator>>,
    pub projects: Option<Arc<dyn ProjectRepository>>,
    pub memory: Option<Arc<dyn MemoryPort>>,
    pub memory_writer: Option<Arc<dyn ApprovedMemoryWriter>>,
    pub skills: Option<Arc<dyn SkillRepository>>,
    pub web_search: Arc<dyn WebSearchProvider>,
    pub web_fetcher: Arc<dyn WebFetcher>,
    pub task_status: Arc<dyn TaskStatusPort>,
    /// `ISHTAR_DATA_DIR`; workspaces live under `workspaces/<project_id>`.
    pub data_dir: PathBuf,
    /// Instance-level `shell.exec` enable. Phase 4 ships `false`.
    pub shell_enabled: bool,
}

impl ToolDeps {
    /// No backing ports wired except the explicitly-unavailable web
    /// search/task providers; every built-in still registers.
    pub fn unavailable(data_dir: PathBuf) -> Self {
        Self {
            artifacts: None,
            projects: None,
            memory: None,
            memory_writer: None,
            skills: None,
            web_search: Arc::new(UnavailableWebSearchProvider),
            web_fetcher: Arc::new(ReqwestWebFetcher::new().expect("reqwest client builds")),
            task_status: Arc::new(UnavailableTaskStatusPort),
            data_dir,
            shell_enabled: false,
        }
    }
}

/// Build the registry with all twelve built-ins wired from `deps`.
pub fn build_registry(deps: ToolDeps) -> Result<ToolRegistry, RegistryError> {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(artifact::CreateArtifactTool::new(
        deps.artifacts.clone(),
    )))?;
    registry.register(Arc::new(artifact::ListArtifactsTool::new(
        deps.artifacts.clone(),
    )))?;
    registry.register(Arc::new(filesystem::ReadFileTool::new(
        deps.data_dir.clone(),
    )))?;
    registry.register(Arc::new(filesystem::WriteFileTool::new(
        deps.data_dir.clone(),
    )))?;
    registry.register(Arc::new(skill::GetSkillTool::new(deps.skills.clone())))?;
    registry.register(Arc::new(memory::RememberTool::new(
        deps.memory_writer.clone(),
    )))?;
    registry.register(Arc::new(memory::SearchTool::new(deps.memory.clone())))?;
    registry.register(Arc::new(project::ReadProjectTool::new(
        deps.projects.clone(),
    )))?;
    registry.register(Arc::new(shell::ShellExecTool::new(
        deps.data_dir.clone(),
        deps.shell_enabled,
    )))?;
    registry.register(Arc::new(task::TaskStatusTool::new(
        deps.task_status.clone(),
    )))?;
    registry.register(Arc::new(web::FetchTool::new(deps.web_fetcher.clone())))?;
    registry.register(Arc::new(web::SearchTool::new(deps.web_search.clone())))?;
    Ok(registry)
}

/// Descriptor builder shared by the built-ins (30 s default timeout).
pub(crate) fn descriptor(
    key: &str,
    name: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
    risk: Risk,
) -> ToolDescriptor {
    ToolDescriptor {
        key: key.to_owned(),
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema,
        risk,
        timeout: Duration::from_secs(30),
    }
}

/// Project workspace root: `ISHTAR_DATA_DIR/workspaces/<project_id>`.
pub fn project_workspace_root(data_dir: &std::path::Path, project_id: Uuid) -> PathBuf {
    data_dir.join("workspaces").join(project_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_deps_still_register_all_builtins() {
        let registry = build_registry(ToolDeps::unavailable(PathBuf::from(".dev/data"))).unwrap();
        assert_eq!(registry.len(), 12);
        let keys: Vec<&str> = registry.list().iter().map(|d| d.key.as_str()).collect();
        assert_eq!(keys, BUILTIN_TOOL_KEYS);
    }
}
