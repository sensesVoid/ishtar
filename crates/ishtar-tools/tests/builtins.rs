//! Built-in tool tests (AGT-02): happy paths and denial/limit paths
//! per tool, with fake ports (no Postgres / sidecar / network).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use ishtar_core::ports::{
    AgentToolAssignment, ApprovedMemoryWriter, ArtifactCreator, CreatedArtifact, FetchResponse,
    MemoryError, MemoryItem, MemoryPort, NewToolRecord, ProjectRepository, RecallPacket,
    RecallRequest, RememberedFact, RepoError, Risk, ScopeRef, SkillDetail, SkillLookup,
    SkillRepoError, SkillRepository, SkillSummary, TaskStatusPort, TaskStatusSnapshot, ToolContext,
    ToolRecord, ToolRepository, WebFetcher, WebSearchProvider, WebSearchResult,
};
use ishtar_domain::artifact::Artifact;
use ishtar_domain::project::{NewProject, Project, ProjectPatch, ProjectStatus};
use ishtar_tools::{
    ToolDeps, UnavailableTaskStatusPort, UnavailableWebSearchProvider, build_registry,
    sync_registry,
};
use serde_json::json;
use uuid::Uuid;

// ---------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------

#[derive(Default)]
struct FakeArtifacts {
    created: Mutex<Vec<(Option<Uuid>, Vec<u8>)>>,
    available: bool,
}

#[async_trait]
impl ArtifactCreator for FakeArtifacts {
    async fn create_csv_artifact(
        &self,
        _project_id: Option<Uuid>,
        _filename: &str,
        _data: Vec<u8>,
    ) -> Result<CreatedArtifact, RepoError> {
        unreachable!("not used by tools")
    }

    async fn list_artifacts(&self, project_id: Option<Uuid>) -> Result<Vec<Artifact>, RepoError> {
        if !self.available {
            return Err(RepoError::Database("down".into()));
        }
        Ok(vec![Artifact {
            id: Uuid::now_v7(),
            project_id,
            name: "Report".to_owned(),
            kind: "markdown".to_owned(),
            mime: "text/markdown".to_owned(),
            size: 12,
            sha256: "abc".to_owned(),
            current_version: 1,
            description: None,
            tags: Vec::new(),
            created_by: "agent".to_owned(),
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            updated_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            deleted_at: None,
        }])
    }

    async fn create_artifact(
        &self,
        project_id: Option<Uuid>,
        filename: &str,
        mime: &str,
        _kind: Option<&str>,
        data: Vec<u8>,
    ) -> Result<CreatedArtifact, RepoError> {
        if !self.available {
            return Err(RepoError::Database("down".into()));
        }
        assert_eq!(mime, "text/markdown");
        self.created
            .lock()
            .unwrap()
            .push((project_id, data.clone()));
        Ok(CreatedArtifact {
            artifact: Artifact {
                id: Uuid::now_v7(),
                project_id,
                name: filename.to_owned(),
                kind: "markdown".to_owned(),
                mime: mime.to_owned(),
                size: data.len() as i64,
                sha256: "def".to_owned(),
                current_version: 1,
                description: None,
                tags: Vec::new(),
                created_by: "agent".to_owned(),
                created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
                updated_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
                deleted_at: None,
            },
        })
    }
}

struct FakeProjects {
    project: Option<Project>,
}

#[async_trait]
impl ProjectRepository for FakeProjects {
    async fn create(&self, _new: NewProject) -> Result<Project, RepoError> {
        Err(RepoError::Database("not used".into()))
    }
    async fn get(&self, id: Uuid) -> Result<Option<Project>, RepoError> {
        Ok(self.project.clone().filter(|p| p.id == id))
    }
    async fn list(&self, _include_archived: bool) -> Result<Vec<Project>, RepoError> {
        Ok(self.project.clone().into_iter().collect())
    }
    async fn update(&self, _id: Uuid, _patch: ProjectPatch) -> Result<Project, RepoError> {
        Err(RepoError::Database("not used".into()))
    }
    async fn archive(&self, _id: Uuid) -> Result<Project, RepoError> {
        Err(RepoError::Database("not used".into()))
    }
}

fn sample_project(id: Uuid) -> Project {
    Project {
        id,
        name: "Atlas".to_owned(),
        description: Some("Maps".to_owned()),
        instructions: "Be precise.".to_owned(),
        status: ProjectStatus::Active,
        metadata: json!({}),
        created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        updated_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        archived_at: None,
        version: 1,
    }
}

#[derive(Default)]
struct FakeMemory {
    search_scopes: Mutex<Vec<ScopeRef>>,
    skills: Mutex<HashMap<i64, SkillDetail>>,
}

#[async_trait]
impl MemoryPort for FakeMemory {
    async fn recall(&self, _request: RecallRequest) -> Result<RecallPacket, MemoryError> {
        Ok(RecallPacket::default())
    }
    async fn search(
        &self,
        scope: ScopeRef,
        _query: &str,
        _limit: u64,
    ) -> Result<Vec<MemoryItem>, MemoryError> {
        self.search_scopes.lock().unwrap().push(scope);
        Ok(vec![MemoryItem {
            kind: "fact".to_owned(),
            id: 5,
            text: "ham is smoked".to_owned(),
            score: 0.9,
            scope: scope.label(),
            statement: Some("ham is smoked".to_owned()),
            ..Default::default()
        }])
    }
    async fn get_fact(
        &self,
        _scope: ScopeRef,
        _id: i64,
    ) -> Result<Option<MemoryItem>, MemoryError> {
        Ok(None)
    }
    async fn list_skills(&self) -> Result<Vec<SkillSummary>, MemoryError> {
        Ok(Vec::new())
    }
    async fn get_skill(&self, id: i64) -> Result<Option<SkillDetail>, MemoryError> {
        Ok(self.skills.lock().unwrap().get(&id).cloned())
    }
}

#[derive(Default)]
struct FakeSkills {
    lookups: Mutex<Vec<i64>>,
    map: HashMap<i64, SkillLookup>,
}

#[async_trait]
impl SkillRepository for FakeSkills {
    async fn list(&self, _include_retired: bool) -> Result<Vec<SkillSummary>, SkillRepoError> {
        Ok(Vec::new())
    }
    async fn resolve(
        &self,
        _ids: &[i64],
    ) -> Result<ishtar_core::ports::ResolvedSkills, SkillRepoError> {
        Ok(Default::default())
    }
    async fn lookup(&self, id: i64) -> Result<SkillLookup, SkillRepoError> {
        self.lookups.lock().unwrap().push(id);
        Ok(self.map.get(&id).cloned().unwrap_or(SkillLookup::Missing))
    }
}

#[derive(Default)]
struct FakeWriter {
    calls: Mutex<Vec<(ScopeRef, String)>>,
}

#[async_trait]
impl ApprovedMemoryWriter for FakeWriter {
    async fn remember_approved(
        &self,
        scope: ScopeRef,
        statement: &str,
        _kind: &str,
        _source: &str,
        _idempotency_key: &str,
    ) -> Result<RememberedFact, MemoryError> {
        self.calls
            .lock()
            .unwrap()
            .push((scope, statement.to_owned()));
        Ok(RememberedFact {
            item: MemoryItem {
                kind: "fact".to_owned(),
                id: 42,
                text: statement.to_owned(),
                scope: scope.label(),
                statement: Some(statement.to_owned()),
                ..Default::default()
            },
            created: true,
        })
    }
}

struct FakeSearch;

#[async_trait]
impl WebSearchProvider for FakeSearch {
    async fn search(&self, query: &str, _limit: usize) -> Result<Vec<WebSearchResult>, String> {
        Ok((0..3)
            .map(|i| WebSearchResult {
                title: format!("{query} #{i}"),
                url: format!("https://example.invalid/{i}"),
                snippet: "hit".to_owned(),
            })
            .collect())
    }
}

#[derive(Default)]
struct FakeFetcher {
    calls: Mutex<Vec<String>>,
    responses: Mutex<HashMap<String, FetchResponse>>,
}

impl FakeFetcher {
    fn respond(&self, url: &str, response: FetchResponse) {
        self.responses
            .lock()
            .unwrap()
            .insert(url.to_owned(), response);
    }
    fn redirect_to(&self, url: &str, location: &str) {
        self.respond(
            url,
            FetchResponse {
                status: 302,
                headers: vec![("location".to_owned(), location.to_owned())],
                body: Vec::new(),
                truncated: false,
            },
        );
    }
}

#[async_trait]
impl WebFetcher for FakeFetcher {
    async fn get(&self, url: &str) -> Result<FetchResponse, String> {
        self.calls.lock().unwrap().push(url.to_owned());
        Ok(self
            .responses
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .unwrap_or(FetchResponse {
                status: 404,
                headers: Vec::new(),
                body: b"missing".to_vec(),
                truncated: false,
            }))
    }
}

struct FakeTasks {
    snapshot: Option<TaskStatusSnapshot>,
    fail: bool,
}

#[async_trait]
impl TaskStatusPort for FakeTasks {
    async fn task_status(
        &self,
        task_id: Uuid,
        _agent_id: Option<Uuid>,
    ) -> Result<Option<TaskStatusSnapshot>, String> {
        if self.fail {
            return Err("task store unavailable".to_owned());
        }
        Ok(self.snapshot.clone().filter(|s| s.task_id == task_id))
    }
}

fn skill(id: i64, retired: bool) -> SkillDetail {
    SkillDetail {
        id,
        name: format!("skill-{id}"),
        body: format!("body of {id}"),
        pattern: None,
        confidence_floor: None,
        trigger_keys: vec!["x".to_owned()],
        version: 1,
        retired,
    }
}

struct Harness {
    data_dir: PathBuf,
    project_id: Uuid,
    agent_id: Uuid,
    artifacts: Arc<FakeArtifacts>,
    memory: Arc<FakeMemory>,
    writer: Arc<FakeWriter>,
    skills: Arc<FakeSkills>,
    fetcher: Arc<FakeFetcher>,
    tasks: Arc<FakeTasks>,
}

fn harness() -> Harness {
    let project_id = Uuid::now_v7();
    let agent_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    let mut map = HashMap::new();
    map.insert(7, SkillLookup::Active(skill(7, false)));
    map.insert(8, SkillLookup::Retired);
    Harness {
        data_dir: std::env::temp_dir().join(format!("ishtar-tools-test-{}", Uuid::now_v7())),
        project_id,
        agent_id,
        artifacts: Arc::new(FakeArtifacts {
            created: Mutex::new(Vec::new()),
            available: true,
        }),
        memory: Arc::new(FakeMemory::default()),
        writer: Arc::new(FakeWriter::default()),
        skills: Arc::new(FakeSkills {
            lookups: Mutex::new(Vec::new()),
            map,
        }),
        fetcher: Arc::new(FakeFetcher::default()),
        tasks: Arc::new(FakeTasks {
            snapshot: Some(TaskStatusSnapshot {
                task_id,
                status: "RUNNING".to_owned(),
                agent_id: Some(agent_id),
                project_id: Some(project_id),
            }),
            fail: false,
        }),
    }
}

impl Harness {
    fn deps(&self) -> ToolDeps {
        ToolDeps {
            artifacts: Some(self.artifacts.clone() as Arc<dyn ArtifactCreator>),
            projects: Some(Arc::new(FakeProjects {
                project: Some(sample_project(self.project_id)),
            }) as Arc<dyn ProjectRepository>),
            memory: Some(self.memory.clone() as Arc<dyn MemoryPort>),
            memory_writer: Some(self.writer.clone() as Arc<dyn ApprovedMemoryWriter>),
            skills: Some(self.skills.clone() as Arc<dyn SkillRepository>),
            web_search: Arc::new(FakeSearch),
            web_fetcher: self.fetcher.clone() as Arc<dyn WebFetcher>,
            task_status: self.tasks.clone() as Arc<dyn TaskStatusPort>,
            data_dir: self.data_dir.clone(),
            shell_enabled: false,
        }
    }

    fn registry(&self) -> ishtar_tools::ToolRegistry {
        build_registry(self.deps()).unwrap()
    }

    fn ctx(&self) -> ToolContext {
        ToolContext::new(self.agent_id).with_project(self.project_id)
    }

    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

#[test]
fn registry_contains_exactly_the_planned_builtins_with_planned_risks() {
    let h = harness();
    let registry = h.registry();
    let got: Vec<(&str, Risk)> = registry
        .list()
        .iter()
        .map(|d| (d.key.as_str(), d.risk))
        .collect();
    assert_eq!(
        got,
        vec![
            ("artifact.create", Risk::Low),
            ("artifact.list", Risk::Low),
            ("filesystem.read", Risk::Medium),
            ("filesystem.write", Risk::High),
            ("get_skill", Risk::Low),
            ("memory.remember", Risk::Medium),
            ("memory.search", Risk::Low),
            ("project.read", Risk::Low),
            ("shell.exec", Risk::Critical),
            ("task.status", Risk::Low),
            ("web.fetch", Risk::Medium),
            ("web.search", Risk::Low),
        ]
    );
    h.cleanup();
}

#[tokio::test]
async fn artifact_create_and_list_happy_and_unavailable() {
    let h = harness();
    let registry = h.registry();
    let out = registry
        .execute(
            "artifact.create",
            h.ctx(),
            json!({"name": "Report", "content": "# Hi", "mime": "text/markdown"}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["version"], 1);
    assert_eq!(out.value["name"], "Report");
    {
        let created = h.artifacts.created.lock().unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].0, Some(h.project_id));
        assert_eq!(created[0].1, b"# Hi");
    }

    let out = registry
        .execute("artifact.list", h.ctx(), json!({}))
        .await
        .unwrap();
    assert_eq!(out.value["artifacts"][0]["name"], "Report");
    assert_eq!(out.value["count"], 1);

    // No execution project and no explicit project: refused, never
    // a cross-project listing by omission.
    let error = registry
        .execute("artifact.list", ToolContext::new(h.agent_id), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_args");

    // Unwired artifacts dependency degrades to tool_unavailable.
    let mut deps = h.deps();
    deps.artifacts = None;
    let registry = build_registry(deps).unwrap();
    let error = registry
        .execute(
            "artifact.create",
            h.ctx(),
            json!({"name": "X", "content": "y"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_unavailable");
    h.cleanup();
}

#[tokio::test]
async fn memory_search_uses_project_scope_by_default_and_global_on_request() {
    let h = harness();
    let registry = h.registry();
    let out = registry
        .execute("memory.search", h.ctx(), json!({"query": "ham"}))
        .await
        .unwrap();
    assert_eq!(out.value["items"][0]["text"], "ham is smoked");
    let out = registry
        .execute(
            "memory.search",
            h.ctx(),
            json!({"query": "ham", "scope": "global"}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["scope"], "global");
    let scopes = h.memory.search_scopes.lock().unwrap().clone();
    assert_eq!(
        scopes,
        vec![ScopeRef::Project(h.project_id), ScopeRef::Global]
    );
    h.cleanup();
}

#[tokio::test]
async fn memory_remember_requires_approval_and_never_bypasses_writer_without_it() {
    let h = harness();
    let registry = h.registry();

    let error = registry
        .execute(
            "memory.remember",
            h.ctx(),
            json!({"statement": "The ham is smoked"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "approval_required");
    assert!(h.writer.calls.lock().unwrap().is_empty());

    let out = registry
        .execute(
            "memory.remember",
            h.ctx().with_approval(),
            json!({"statement": "The ham is smoked"}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["fact_id"], 42);
    assert_eq!(out.value["created"], true);
    let calls = h.writer.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, ScopeRef::Project(h.project_id));
    h.cleanup();
}

#[tokio::test]
async fn web_search_caps_results_and_reports_unavailable_provider() {
    let h = harness();
    let registry = h.registry();
    let out = registry
        .execute(
            "web.search",
            h.ctx(),
            json!({"query": "ishtar", "limit": 2}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["results"].as_array().unwrap().len(), 2);
    assert_eq!(out.value["truncated"], true);

    let mut deps = h.deps();
    deps.web_search = Arc::new(UnavailableWebSearchProvider);
    let registry = build_registry(deps).unwrap();
    let error = registry
        .execute("web.search", h.ctx(), json!({"query": "ishtar"}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_unavailable");
    h.cleanup();
}

#[tokio::test]
async fn web_fetch_happy_redirect_and_ssrf_denials() {
    let h = harness();
    // Public IP literal: DNS resolution is local/deterministic and the
    // fake fetcher answers without any network.
    let base = "http://93.184.216.34";
    h.fetcher.respond(
        &format!("{base}/hello"),
        FetchResponse {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: b"hello web".to_vec(),
            truncated: false,
        },
    );
    h.fetcher.redirect_to(&format!("{base}/jump"), "/hello");
    h.fetcher
        .redirect_to(&format!("{base}/evil"), "http://127.0.0.1/admin");
    h.fetcher
        .redirect_to(&format!("{base}/evil6"), "http://[::1]/admin");
    h.fetcher.redirect_to(&format!("{base}/loop"), "/loop");
    // Public IPv6 literal: classification is local (no DNS), and the
    // fake fetcher answers without any network.
    h.fetcher.respond(
        "http://[2606:4700:4700::1111]/hello",
        FetchResponse {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: b"hello ipv6".to_vec(),
            truncated: false,
        },
    );

    let registry = h.registry();
    let out = registry
        .execute(
            "web.fetch",
            h.ctx(),
            json!({"url": format!("{base}/hello")}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["body"], "hello web");
    assert_eq!(out.value["status"], 200);

    let out = registry
        .execute("web.fetch", h.ctx(), json!({"url": format!("{base}/jump")}))
        .await
        .unwrap();
    assert_eq!(out.value["body"], "hello web");

    // Redirect into loopback is re-checked and blocked; the
    // loopback URL itself must never reach the fetcher.
    let before = h.fetcher.calls.lock().unwrap().len();
    let error = registry
        .execute("web.fetch", h.ctx(), json!({"url": format!("{base}/evil")}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ssrf_blocked");
    let calls = h.fetcher.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), before + 1);
    assert!(!calls.iter().any(|u| u.contains("127.0.0.1")));

    // Redirect into an IPv6 loopback literal is re-checked (and
    // classified locally, not via DNS) and blocked; the loopback
    // URL itself must never reach the fetcher.
    let before = h.fetcher.calls.lock().unwrap().len();
    let error = registry
        .execute(
            "web.fetch",
            h.ctx(),
            json!({"url": format!("{base}/evil6")}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ssrf_blocked");
    let calls = h.fetcher.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), before + 1);
    assert!(!calls.iter().any(|u| u.contains("[::1]")));

    // Public IPv6 literal fetches normally.
    let out = registry
        .execute(
            "web.fetch",
            h.ctx(),
            json!({"url": "http://[2606:4700:4700::1111]/hello"}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["body"], "hello ipv6");

    let before = h.fetcher.calls.lock().unwrap().len();
    for (url, code) in [
        ("http://127.0.0.1/secret", "ssrf_blocked"),
        ("http://169.254.169.254/latest/meta-data", "ssrf_blocked"),
        ("http://[::1]/secret", "ssrf_blocked"),
        ("http://[::ffff:127.0.0.1]/secret", "ssrf_blocked"),
        ("http://[fe80::1]/secret", "ssrf_blocked"),
        ("http://[fd00::1]/secret", "ssrf_blocked"),
        ("http://[fc00::1]/secret", "ssrf_blocked"),
        ("http://localhost/secret", "ssrf_blocked"),
        ("http://app.localhost/secret", "ssrf_blocked"),
        ("file:///etc/passwd", "invalid_args"),
        ("ftp://example.com/x", "invalid_args"),
        ("https://user:pass@93.184.216.34/x", "invalid_args"),
        ("http://nonexistent.invalid/secret", "web_fetch_dns_failed"),
    ] {
        let error = registry
            .execute("web.fetch", h.ctx(), json!({"url": url}))
            .await
            .unwrap_err();
        assert_eq!(error.code(), code, "url={url}");
    }
    // None of the denied URLs above may reach the fetcher.
    assert_eq!(h.fetcher.calls.lock().unwrap().len(), before);

    // Redirect loop is bounded.
    let error = registry
        .execute("web.fetch", h.ctx(), json!({"url": format!("{base}/loop")}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "web_fetch_redirect_limit");
    h.cleanup();
}

#[tokio::test]
async fn project_read_happy_missing_and_not_found() {
    let h = harness();
    let registry = h.registry();
    let out = registry
        .execute("project.read", h.ctx(), json!({}))
        .await
        .unwrap();
    assert_eq!(out.value["name"], "Atlas");
    assert_eq!(out.value["instructions"], "Be precise.");

    let error = registry
        .execute("project.read", ToolContext::default(), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_args");

    let error = registry
        .execute(
            "project.read",
            h.ctx(),
            json!({"project_id": Uuid::now_v7().to_string()}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "project_not_found");
    h.cleanup();
}

#[tokio::test]
async fn task_status_happy_owner_check_and_unavailable() {
    let h = harness();
    let registry = h.registry();
    let task_id = h.tasks.snapshot.as_ref().unwrap().task_id;
    let out = registry
        .execute(
            "task.status",
            h.ctx(),
            json!({"task_id": task_id.to_string()}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["status"], "RUNNING");

    // Snapshot owned by another agent is refused.
    let other = ToolContext::new(Uuid::now_v7()).with_project(h.project_id);
    let error = registry
        .execute(
            "task.status",
            other,
            json!({"task_id": task_id.to_string()}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "task_not_owned");

    let error = registry
        .execute("task.status", ToolContext::default(), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_args");

    // The shipped AGT-02 port is unavailable until AGT-04.
    let mut deps = h.deps();
    deps.task_status = Arc::new(UnavailableTaskStatusPort);
    let registry = build_registry(deps).unwrap();
    let error = registry
        .execute(
            "task.status",
            h.ctx(),
            json!({"task_id": task_id.to_string()}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_unavailable");
    h.cleanup();
}

#[tokio::test]
async fn filesystem_read_write_happy_and_traversal_denials() {
    let h = harness();
    let registry = h.registry();
    let workspace = h.data_dir.join("workspaces").join(h.project_id.to_string());
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "workspace note").unwrap();

    let out = registry
        .execute("filesystem.read", h.ctx(), json!({"path": "note.txt"}))
        .await
        .unwrap();
    assert_eq!(out.value["content"], "workspace note");
    assert_eq!(out.value["truncated"], false);

    for bad in [
        "../escape.txt",
        "a/../../escape.txt",
        "/abs.txt",
        "C:\\abs.txt",
    ] {
        let error = registry
            .execute("filesystem.read", h.ctx(), json!({"path": bad}))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_args", "path={bad}");
    }

    // No project in context: workspace tools refuse outright.
    let error = registry
        .execute(
            "filesystem.read",
            ToolContext::new(h.agent_id),
            json!({"path": "note.txt"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_args");

    let error = registry
        .execute("filesystem.read", h.ctx(), json!({"path": "missing.txt"}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "file_not_found");

    // Write without approval: refused before anything is created.
    let error = registry
        .execute(
            "filesystem.write",
            h.ctx(),
            json!({"path": "sub/dir/new.txt", "content": "data"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "approval_required");
    assert!(!workspace.join("sub/dir/new.txt").exists());

    let out = registry
        .execute(
            "filesystem.write",
            h.ctx().with_approval(),
            json!({"path": "sub/dir/new.txt", "content": "data"}),
        )
        .await
        .unwrap();
    assert_eq!(out.value["size_bytes"], 4);
    assert_eq!(
        std::fs::read(workspace.join("sub/dir/new.txt")).unwrap(),
        b"data"
    );

    // Overwrite replaces atomically.
    registry
        .execute(
            "filesystem.write",
            h.ctx().with_approval(),
            json!({"path": "sub/dir/new.txt", "content": "v2"}),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(workspace.join("sub/dir/new.txt")).unwrap(),
        b"v2"
    );

    let error = registry
        .execute(
            "filesystem.write",
            h.ctx().with_approval(),
            json!({"path": "../escape.txt", "content": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_args");
    assert!(!h.data_dir.join("workspaces").join("escape.txt").exists());
    h.cleanup();
}

#[tokio::test]
async fn shell_exec_is_disabled_unless_agent_and_instance_both_enable() {
    let h = harness();
    let args = if cfg!(windows) {
        json!({"argv": ["cmd.exe", "/c", "echo", "hello-shell"]})
    } else {
        json!({"argv": ["echo", "hello-shell"]})
    };

    // Instance disabled (the Phase 4 ship configuration) wins over
    // agent enablement + approval.
    let registry = h.registry();
    let error = registry
        .execute("shell.exec", h.ctx().with_approval(), args.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_disabled");

    // Instance enabled but agent assignment not enabled: disabled.
    let mut deps = h.deps();
    deps.shell_enabled = true;
    let registry = build_registry(deps).unwrap();
    let mut ctx = h.ctx().with_approval();
    ctx.agent_tool_enabled = false;
    let error = registry
        .execute("shell.exec", ctx, args.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_disabled");

    // Both enabled but no approval: approval_required.
    let error = registry
        .execute("shell.exec", h.ctx(), args.clone())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "approval_required");

    // Both enabled + approval: argv-array execution in the sandbox.
    let out = registry
        .execute("shell.exec", h.ctx().with_approval(), args)
        .await
        .unwrap();
    assert_eq!(out.value["exit_code"], 0);
    assert!(
        out.value["stdout"]
            .as_str()
            .unwrap()
            .contains("hello-shell"),
        "{out:?}"
    );
    h.cleanup();
}

#[tokio::test]
async fn get_skill_enforces_assignment_and_retirement() {
    let h = harness();
    let registry = h.registry();
    let ctx = h.ctx().with_skills(vec![7, 8, 9]);

    let out = registry
        .execute("get_skill", ctx.clone(), json!({"skill_id": 7}))
        .await
        .unwrap();
    assert_eq!(out.value["body"], "body of 7");

    // Unassigned: refused without even loading the skill.
    let before = h.skills.lookups.lock().unwrap().len();
    let error = registry
        .execute("get_skill", ctx.clone(), json!({"skill_id": 1234}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "skill_not_assigned");
    assert_eq!(h.skills.lookups.lock().unwrap().len(), before);

    let error = registry
        .execute("get_skill", ctx.clone(), json!({"skill_id": 8}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "skill_retired");

    let error = registry
        .execute("get_skill", ctx, json!({"skill_id": 9}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "skill_not_found");
    h.cleanup();
}

/// In-memory `ToolRepository` mirroring the Postgres projection
/// semantics (upsert preserves id/enabled on conflict).
#[derive(Default)]
struct FakeToolRepo {
    tools: Mutex<HashMap<String, ToolRecord>>,
}

#[async_trait]
impl ToolRepository for FakeToolRepo {
    async fn upsert(&self, new: NewToolRecord) -> Result<ToolRecord, RepoError> {
        let mut tools = self.tools.lock().unwrap();
        if let Some(existing) = tools.get(&new.descriptor.key) {
            let record = ToolRecord {
                id: existing.id,
                descriptor: new.descriptor,
                handler: new.handler,
                enabled: existing.enabled,
                created_at: existing.created_at,
            };
            tools.insert(record.key().to_owned(), record.clone());
            return Ok(record);
        }
        let record = ToolRecord {
            id: Uuid::now_v7(),
            descriptor: new.descriptor,
            handler: new.handler,
            enabled: new.enabled,
            created_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        };
        tools.insert(record.key().to_owned(), record.clone());
        Ok(record)
    }

    async fn list(&self, enabled_only: bool) -> Result<Vec<ToolRecord>, RepoError> {
        Ok(self
            .tools
            .lock()
            .unwrap()
            .values()
            .filter(|record| !enabled_only || record.enabled)
            .cloned()
            .collect())
    }

    async fn find_by_key(&self, key: &str) -> Result<Option<ToolRecord>, RepoError> {
        Ok(self.tools.lock().unwrap().get(key).cloned())
    }

    async fn set_enabled(&self, key: &str, enabled: bool) -> Result<ToolRecord, RepoError> {
        let mut tools = self.tools.lock().unwrap();
        let record = tools.get_mut(key).ok_or(RepoError::NotFound)?;
        record.enabled = enabled;
        Ok(record.clone())
    }

    async fn assign(
        &self,
        _agent_id: Uuid,
        _tool_id: Uuid,
        _config: serde_json::Value,
        _enabled: bool,
    ) -> Result<AgentToolAssignment, RepoError> {
        Err(RepoError::Database("not used".into()))
    }

    async fn unassign(&self, _agent_id: Uuid, _tool_id: Uuid) -> Result<bool, RepoError> {
        Ok(false)
    }

    async fn list_agent_tools(
        &self,
        _agent_id: Uuid,
    ) -> Result<Vec<AgentToolAssignment>, RepoError> {
        Ok(Vec::new())
    }

    async fn agent_tool(
        &self,
        _agent_id: Uuid,
        _tool_key: &str,
    ) -> Result<Option<AgentToolAssignment>, RepoError> {
        Ok(None)
    }
}

#[tokio::test]
async fn sync_registry_projects_builtins_with_shell_disabled_and_preserves_toggles() {
    use ishtar_tools::ToolRegistry;

    let h = harness();
    let registry: ToolRegistry = h.registry();
    let repo = FakeToolRepo::default();

    let synced = sync_registry(&repo, &registry).await.unwrap();
    assert_eq!(synced.len(), 12);
    for record in &synced {
        assert_eq!(record.handler, record.key());
        if record.key() == "shell.exec" {
            assert!(!record.enabled, "shell.exec ships disabled");
        } else {
            assert!(record.enabled, "{} starts enabled", record.key());
        }
    }

    // An operator toggle survives a startup re-sync, as does the id.
    let before = repo.find_by_key("artifact.create").await.unwrap().unwrap();
    repo.set_enabled("artifact.create", false).await.unwrap();
    let resynced = sync_registry(&repo, &registry).await.unwrap();
    assert_eq!(resynced.len(), 12);
    let after = repo.find_by_key("artifact.create").await.unwrap().unwrap();
    assert_eq!(after.id, before.id);
    assert!(!after.enabled);
    h.cleanup();
}

#[tokio::test]
async fn reqwest_fetcher_reads_a_real_local_http_response() {
    // Direct fetcher test (bypasses the tool SSRF guard, which would
    // block loopback): proves the production reqwest adapter works.
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/hello"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("wiremock hello")
                .insert_header("content-type", "text/plain"),
        )
        .mount(&server)
        .await;

    let fetcher = ishtar_tools::ReqwestWebFetcher::new().unwrap();
    let url = format!("{}/hello", server.uri());
    let response = fetcher.get(&url).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"wiremock hello");
    assert!(!response.truncated);
}
