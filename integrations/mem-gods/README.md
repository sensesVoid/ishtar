# Mem_Gods sidecar (MEM-01)

`sidecar.py` is the supervised Python process behind ISHTAR's `ishtar-memory`
crate. It imports the installed `mem_gods` package (ADR-003: Mem_Gods owns
facts, skills, and vectors; ISHTAR never copies a skill body into Postgres)
and exposes a narrow, audited JSON-RPC surface over stdio. Scope routing —
which SQLite file a `db_path` refers to — is MEM-02's job; this sidecar only
executes one request against one database file at a time.

## Runtime

| Variable | Default | Purpose |
|---|---|---|
| `MEM_GODS_PYTHON` | `python` | Sidecar interpreter (Python 3.12 with `mem_gods==1.0.2`, see `requirements.txt`) |
| `MEM_GODS_SIDECAR` | `integrations/mem-gods/sidecar.py` | This entrypoint |
| `MEM_GODS_DB_ROOT` | `./.dev/memory` | Scope DB root (global + per-project DB files live under it; routing is MEM-02) |
| `MEM_GODS_TIMEOUT_MS` | `10000` | Supervisor request timeout |
| `MEM_GODS_RECALL_TIMEOUT_MS` | `2000` | Recall deadline (must be below the request timeout) |

Install with `pip install -r integrations/mem-gods/requirements.txt` into the
interpreter selected by `MEM_GODS_PYTHON`. Do not edit the `mem_gods` source
checkout for ISHTAR work; if the installed package's capabilities change (see
below), fix the sidecar's capability probes, not upstream.

## Protocol

Newline-delimited JSON-RPC 2.0 over stdio: one request per line on stdin, one
response per line on stdout. **stdout is protocol-only** — all logs go to
stderr. Requests carry a monotonically increasing `id`; the supervisor's
reader task dispatches responses by id. `PROTOCOL_VERSION` is `1` and is
returned by `health`; the supervisor refuses a mismatched protocol or schema
version at startup.

| Method | Params | Result |
|---|---|---|
| `health` | `{db_paths?}` | `{ok, schema_version, protocol_version, degraded, dbs: [{path, ok, error?}]}` |
| `ensure_db` | `{db_path}` | `{ok, created, schema_version}` (opens read-write via `open_db`; creates schema v1 on first use) |
| `recall` | `{db_path, scope, query, budget_tokens?, include_skills?}` | `{items: [{kind, id, text, score, why, tokens, scope}], tokens, degraded}` |
| `search` | `{db_path, scope, query, limit?}` | `{items: [...]}` (same item shape) |
| `get_fact` | `{db_path, scope, id}` | `{item \| null}` |
| `list_skills` | `{db_path}` | `{skills: [{id, name, trigger_keys, version, retired}]}` |
| `get_skill` | `{db_path, id}` | `{skill \| null, retired}` |
| `remember` | `{db_path, scope, statement, kind?, source?, idempotency_key?}` | `{item, created}` |
| `correct` | `{db_path, scope, old_id, statement, actor?, idempotency_key?}` | `{item, outcome}` |
| `reverse` | `{db_path, scope, fact_id, actor?}` | `{ok}` |
| `archive` | `{db_path, scope, fact_id, actor?}` | `{ok}` |
| `shutdown` | `{}` | `{ok}` then the process exits |

Writes use `BEGIN IMMEDIATE` transactions and rebuild the affected row vector
with `mem_gods.vectors.encode_text`. `remember` rejects empty/oversized
(> 2,000 chars) statements and suspected secrets (error `-32001`,
`secret_detected: <pattern-class>` — the class only, never the value), dedupes
on the normalized current statement, and is idempotent via the `meta` key
`ishtar:idem:<key>` → fact id; every write touches `ishtar:last_write`.
`correct` inserts the challenger fact, then calls
`mem_gods.supersede.apply_correction(old, new, "human", 1.0)` (which owns its
own transaction) and returns its outcome (`corrected`/`superseded`/`tension`).
`archive` is a reversible human `tx_to` retirement; `reverse` calls
`supersede.reverse`.

Error codes: `-32700` parse, `-32600` invalid request, `-32601` unknown
method, `-32602` invalid params, `-32603` internal, `-32001` secret detected,
`-32004` not found.

## Installed-package compatibility

The verified runtime is `mem_gods` **1.0.2** (schema v1), confirmed against
the live package: `fact` carries a `vec` column, a `meta` table exists,
`recall(conn, scope, query, budget_tokens, tier)` takes no `vectors`
argument, and there is no `VectorStore`/`vectors.bin` — row vectors plus
`mem_gods.vectors.scan_pairs` serve search and recall. `sidecar.py` probes
the live package and SQLite schema (`PRAGMA table_info(fact)`, signature
inspection, optional imports) and still tolerates the older 0.1.0 shape
(vectors in `vectors.bin` via `VectorStore`, no `fact.vec`, no `meta`,
`recall` taking a `vectors` argument) should that pin ever be restored:
after a committed write it appends/rebuilds `vectors.bin` only when
`VectorStore` exists. SQLite remains the source of truth either way.

## Quick smoke

```powershell
$env:MEM_GODS_PYTHON = "python"
$env:MEM_GODS_SIDECAR = "integrations/mem-gods/sidecar.py"
cargo test -p ishtar-memory live_sidecar_smoke -- --ignored --nocapture
```

The ignored live test starts this sidecar through the real Rust supervisor,
runs health/remember/recall/correct/archive against a temporary database,
and cleans up after itself. Unit/CI runs use the fake-sidecar contract tests
in `crates/ishtar-memory/tests/sidecar_contract.rs` instead.
