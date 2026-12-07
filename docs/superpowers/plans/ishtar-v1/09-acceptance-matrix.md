# Acceptance Matrix

**Parent:** `README.md`

## PRD acceptance tests → build plan

| # | PRD test | Phase | Work packages |
|---|---|---|---|
| 1 | Open ISHTAR and see the workspace | 0 | FND-05 |
| 2 | Connect to the OpenCode gateway | 1 | COR-01 |
| 3 | Select a model and start a session | 1 | COR-02, COR-04 |
| 4 | Create a project | 0–1 | FND-03, COR-05 |
| 5 | Ask for a generated dashboard | 2 | GUI-02, GUI-03 |
| 6 | Stream and render the OpenUI interface | 2 | GUI-03, GUI-06 |
| 7 | Create an agent | 4 | AGT-01, AGT-07 |
| 8 | Assign a skill and an authorised tool | 4 | AGT-01, AGT-02, AGT-07 |
| 9 | Give the agent a measurable objective | 4 | AGT-04, AGT-07 |
| 10 | Agent retrieves relevant memory | 3–4 | MEM-03, AGT-03 |
| 11 | Agent plans and executes its task | 4 | AGT-03, AGT-04 |
| 12 | Restricted operations trigger approval | 4 | AGT-05 |
| 13 | Agent produces an artifact | 4 | AGT-02, AGT-06 |
| 14 | Inspect artifact and execution history | 4–5 | AGT-06, AUT-04, AUT-05 |
| 15 | Schedule a recurring task | 5 | AUT-01, AUT-05 |
| 16 | Backend executes without the browser | 5 | AUT-02 |
| 17 | Restart and inspect persisted records | 0–5 | FND-04 + all repos |

Every row has an owning phase and work packages; the phase file's gate table
defines the proof. A phase gate is not passed until its rows are demonstrated,
not only unit-tested.

## P0 MVP coverage

| P0 item | Phase |
|---|---|
| React shell | 0 |
| Rust backend | 0 |
| OpenCode integration | 1 |
| Model selector | 1 |
| Chat and sessions | 1 |
| Projects | 0–1 |
| OpenUI rendering | 2 |
| Mem_Gods integration | 3 |
| Basic memory manager | 3 |
| Agent Manager | 4 |
| Single-agent execution | 4 |
| Tool registry | 4 |
| Approval system | 4 |
| Basic scheduler | 5 |
| Artifact storage | 1, 5 |

## Phase gates

| Phase | Gate demo |
|---|---|
| 0 | Create a project; see live events; restart; data and events survive |
| 1 | Chat with two models; stream, stop, retry; project context; artifact |
| 2 | Stream a dashboard; filter; export; reload replays without a model call |
| 3 | Correct a fact; recall reflects it; kill sidecar; chat still works |
| 4 | Create agent; run objective; approve a restricted tool; inspect artifact |
| 5 | Schedule a task; close browser; restart; output still available |
| 6 | Propose/evaluate/publish/rollback; MCP; WASM plugin; restore drill |

## P1 and P2 placement

Items not built in v1 have a seam, not a hidden promise.

| Item | Placement |
|---|---|
| Agent teams | Post-v1 (P1); `parent_task_id` and `task.delegate` seams exist |
| Workflow builder UI | Post-v1 (P1); Phase 5 engine and DAG schema are ready |
| Advanced memory controls | Post-v1 (P1); Memory Manager and `MemoryPort` are the seam |
| MCP management | Built in v1 (EXT-03) |
| Skills import/export | Mem_Gods owns skills; ISHTAR exposes the catalog, no importer |
| Advanced scheduler | Post-v1 (P1); cron, windows, misfire, and retries cover the v1 need |
| Execution debugger | AGT-06 timeline and tool-call detail are the v1 debugger |
| Model routing | Post-v1 (P1); one model per agent in v1 |
| SQAC | Post-v1, behind `MemoryPort` |
| WASM plugins | Minimal sandbox in EXT-04; a plugin ecosystem is P2 |
| Distributed workers | Post-v1 (P2); single worker plus hot spare |
| Multi-user | Post-v1 (P2); bearer token only |
