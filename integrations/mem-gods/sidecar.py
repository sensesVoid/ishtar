#!/usr/bin/env python3
"""ISHTAR Mem_Gods sidecar: newline-delimited JSON-RPC 2.0 over stdio (MEM-01).

One request per line on stdin, one response per line on stdout. stdout is
protocol-only; every log line goes to stderr. The process is supervised by
the Rust ``ishtar-memory`` crate, which owns spawn, health handshake,
timeouts, restart backoff, and graceful shutdown (the ``shutdown`` method
below replies and exits).

Methods (params are JSON objects):

    health({db_paths?}) -> {ok, schema_version, protocol_version, degraded,
                            dbs: [{path, ok, error?}]}
    ensure_db({db_path}) -> {ok, created, schema_version}
    recall({db_path, scope, query, budget_tokens?, include_skills?}) ->
        {items: [{kind, id, text, score, why, tokens, scope}], tokens, degraded}
    search({db_path, scope, query, limit?}) -> {items: [...]}
    get_fact({db_path, scope, id}) -> {item | null}
    list_skills({db_path}) -> {skills: [{id, name, trigger_keys, version, retired}]}
    get_skill({db_path, id}) -> {skill | null, retired}
    remember({db_path, scope, statement, kind?, source?, idempotency_key?}) ->
        {item, created}
    correct({db_path, scope, old_id, statement, actor?, idempotency_key?}) ->
        {item, outcome}
    reverse({db_path, scope, fact_id, actor?}) -> {ok}
    archive({db_path, scope, fact_id, actor?}) -> {ok}
    shutdown({}) -> {ok}   (replies, then exits)

Reads open read-only SQLite connections. Writes open read-write via
``mem_gods.db.open_db`` (which owns schema creation/migration), run under
``BEGIN IMMEDIATE``, and rebuild the row vector with
``mem_gods.vectors.encode_text`` (``fact.vec`` when the column exists, and
the ``vectors.bin`` VectorStore when the installed package provides one).

There is no public ``remember()`` in mem_gods; this sidecar is the narrow,
audited write path ISHTAR uses instead of reimplementing extraction. Every
write records an idempotency key in ``meta`` as ``ishtar:idem:<key>`` ->
fact id (replayed writes return the same row) and touches
``ishtar:last_write`` for health.

Compatibility note: the verified ``mem_gods`` 1.0.2 package stores row
vectors in ``fact.vec``, ships a ``meta`` table, and its ``recall`` takes
no ``vectors`` argument. This sidecar probes the live package/SQLite
schema and also supports the older 0.1.0 shape (vectors only in
``vectors.bin`` via ``VectorStore``, no ``fact.vec``, no ``meta``,
``recall`` taking a ``vectors`` argument), so it works with whichever
``mem_gods`` the configured interpreter (``MEM_GODS_PYTHON``) imports.
"""

from __future__ import annotations

import inspect
import json
import re
import sqlite3
import sys
import time
import traceback
from pathlib import Path
from urllib.parse import quote

PROTOCOL_VERSION = 1
MAX_STATEMENT_CHARS = 2000
BUSY_TIMEOUT_MS = 5000

# JSON-RPC 2.0 reserved codes plus ISHTAR-specific server error codes.
ERR_PARSE = -32700
ERR_INVALID_REQUEST = -32600
ERR_METHOD_NOT_FOUND = -32601
ERR_INVALID_PARAMS = -32602
ERR_INTERNAL = -32603
ERR_SECRET_DETECTED = -32001
ERR_NOT_FOUND = -32004

# Suspected-secret shapes. Messages name the pattern class only, never the
# matched value, so nothing secret-bearing reaches logs or error replies.
_SECRET_PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("private_key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("aws_access_key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("github_token", re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{20,}\b")),
    ("github_token", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b")),
    ("api_key", re.compile(r"\bsk-(?:ant-)?[A-Za-z0-9_-]{20,}\b")),
    ("jwt", re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")),
    ("bearer_token", re.compile(r"\bBearer\s+[A-Za-z0-9._-]{10,}", re.IGNORECASE)),
    (
        "secret_assignment",
        re.compile(
            r"\b(?:password|passwd|secret|api[_-]?key|access[_-]?token)\s*[:=]\s*\S{8,}",
            re.IGNORECASE,
        ),
    ),
]


def log(message: str) -> None:
    print(f"[mem-gods-sidecar] {message}", file=sys.stderr, flush=True)


class RpcError(Exception):
    def __init__(self, code: int, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


def invalid_params(message: str) -> RpcError:
    return RpcError(ERR_INVALID_PARAMS, message)


# ---------------------------------------------------------------------------
# mem_gods imports (resolved against the configured interpreter's package).
# ---------------------------------------------------------------------------

try:
    from mem_gods import recall as _recall_mod
    from mem_gods import supersede as _supersede_mod
    from mem_gods.db import SCHEMA_VERSION, open_db
    from mem_gods.recall import estimate_tokens, recall as _mem_recall
    from mem_gods.vectors import ENC_VER, encode_text

    try:  # 0.1.0 vector sidecar file; absent in mem_gods 1.0.2 (row `fact.vec`)
        from mem_gods.vectors import VectorStore
    except Exception:  # pragma: no cover - depends on installed package
        VectorStore = None  # type: ignore[assignment]

    try:  # row-vector scan helper (1.0.2); absent in 0.1.0 (VectorStore scan)
        from mem_gods.vectors import scan_pairs as _scan_pairs
    except Exception:  # pragma: no cover - depends on installed package
        _scan_pairs = None  # type: ignore[assignment]
except Exception as exc:  # pragma: no cover - reported via health/main guard
    log(f"failed to import mem_gods: {exc!r}")
    raise


_RECALL_TAKES_VECTORS = "vectors" in inspect.signature(_mem_recall).parameters


def now_ms() -> int:
    return int(time.time() * 1000)


def normalize(statement: str) -> str:
    return " ".join(statement.split()).casefold()


def require_secret_free(statement: str) -> None:
    for name, pattern in _SECRET_PATTERNS:
        if pattern.search(statement):
            raise RpcError(ERR_SECRET_DETECTED, f"secret_detected: {name}")


def validate_statement(statement: object) -> str:
    if not isinstance(statement, str):
        raise invalid_params("statement must be a string")
    text = statement.strip()
    if not text:
        raise invalid_params("statement must not be empty")
    if len(text) > MAX_STATEMENT_CHARS:
        raise invalid_params(
            f"statement is {len(text)} chars; maximum is {MAX_STATEMENT_CHARS}"
        )
    require_secret_free(text)
    return text


def require_db_path(params: dict) -> Path:
    db_path = params.get("db_path")
    if not isinstance(db_path, str) or not db_path.strip():
        raise invalid_params("db_path is required")
    return Path(db_path)


def optional_str(params: dict, name: str, default: str = "") -> str:
    value = params.get(name, default)
    if value is None:
        return default
    if not isinstance(value, str):
        raise invalid_params(f"{name} must be a string")
    return value


def scope_dir_of(db_path: Path) -> Path:
    return db_path.parent


def vectors_path_of(db_path: Path) -> Path:
    return scope_dir_of(db_path) / "vectors.bin"


def read_only_conn(db_path: Path) -> sqlite3.Connection:
    """Read-only connection with a 5 s busy timeout."""
    resolved = db_path.resolve()
    uri = "file:" + quote(resolved.as_posix(), safe="/:") + "?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=BUSY_TIMEOUT_MS / 1000)
    conn.row_factory = sqlite3.Row
    conn.execute(f"PRAGMA busy_timeout={BUSY_TIMEOUT_MS}")
    return conn


def write_conn(db_path: Path) -> sqlite3.Connection:
    """Read-write connection; mem_gods owns schema creation/migration."""
    conn = open_db(scope_dir_of(db_path))
    ensure_meta(conn)
    return conn


def ensure_meta(conn: sqlite3.Connection) -> None:
    """mem_gods 1.0.2 ships `meta`; 0.1.0 does not, so ensure it exists."""
    conn.execute(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)"
    )


def meta_touch(conn: sqlite3.Connection, key: str, value: str) -> None:
    conn.execute(
        "INSERT INTO meta(key, value) VALUES(?,?)"
        " ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (key, value),
    )


def fact_columns(conn: sqlite3.Connection) -> set[str]:
    return {row[1] for row in conn.execute("PRAGMA table_info(fact)")}


def fact_item(row: sqlite3.Row, scope: str, score: float = 1.0, why: str = "") -> dict:
    keys = row.keys()
    statement = row["statement"]
    return {
        "kind": row["kind"] or "fact",
        "id": row["id"],
        "text": statement,
        "statement": statement,
        "score": score,
        "why": why or "fact",
        "tokens": estimate_tokens(statement),
        "scope": scope,
        "episode_id": row["episode_id"] if "episode_id" in keys else None,
        "subject": row["subject"] if "subject" in keys else None,
        "predicate": row["predicate"] if "predicate" in keys else None,
        "object": row["object"] if "object" in keys else None,
        "salience": row["salience"] if "salience" in keys else None,
        "valid_from": row["valid_from"] if "valid_from" in keys else None,
        "valid_to": row["valid_to"] if "valid_to" in keys else None,
        "tx_from": row["tx_from"] if "tx_from" in keys else None,
        "tx_to": row["tx_to"] if "tx_to" in keys else None,
        "contradicts": row["contradicts"] if "contradicts" in keys else None,
        "superseded_by": row["superseded_by"] if "superseded_by" in keys else None,
    }


def get_fact_row(conn: sqlite3.Connection, fact_id: int) -> sqlite3.Row | None:
    return conn.execute("SELECT * FROM fact WHERE id=?", (fact_id,)).fetchone()


def idempotent_fact(
    conn: sqlite3.Connection, idempotency_key: str | None
) -> sqlite3.Row | None:
    """Replay lookup: meta ishtar:idem:<key> -> fact id."""
    if not idempotency_key:
        return None
    ensure_meta(conn)
    row = conn.execute(
        "SELECT value FROM meta WHERE key=?", (f"ishtar:idem:{idempotency_key}",)
    ).fetchone()
    if row is None:
        return None
    return get_fact_row(conn, int(row[0]))


def insert_fact(
    conn: sqlite3.Connection,
    statement: str,
    kind: str,
    contradicts: int | None = None,
) -> tuple[int, bytes]:
    """Insert one fact row inside the caller's transaction; return (id, vec)."""
    when = now_ms()
    vec = encode_text(statement)
    columns = ["statement", "kind", "valid_from", "tx_from", "enc_ver"]
    values: list[object] = [statement, kind, when, when, ENC_VER]
    if "vec" in fact_columns(conn):
        columns.append("vec")
        values.append(vec)
    if contradicts is not None:
        columns.append("contradicts")
        values.append(contradicts)
    placeholders = ",".join("?" * len(columns))
    cursor = conn.execute(
        f"INSERT INTO fact ({','.join(columns)}) VALUES ({placeholders})", values
    )
    return int(cursor.lastrowid), vec


def sync_vector_file(conn: sqlite3.Connection, db_path: Path, fact_id: int, vec: bytes) -> None:
    """Append the new hypervector to vectors.bin (mem_gods 0.1.0 only).

    The file is a derived cache (SQLite is the truth), so failures degrade
    to a rebuild attempt from the fact statements and then a stderr warning
    rather than failing the already-committed write.
    """
    if VectorStore is None:
        return
    store = VectorStore(vectors_path_of(db_path))
    try:
        store.append(fact_id, vec)
        return
    except Exception as exc:
        log(f"vector append failed for fact {fact_id} ({exc!r}); rebuilding vectors.bin")
    try:
        pairs = [
            (int(row["id"]), encode_text(row["statement"]))
            for row in conn.execute("SELECT id, statement FROM fact ORDER BY id")
        ]
        VectorStore(vectors_path_of(db_path)).rebuild(pairs)
    except Exception as exc:  # pragma: no cover - derived cache only
        log(f"vector rebuild failed ({exc!r}); recall may miss recent facts")


def finish_write(
    conn: sqlite3.Connection,
    db_path: Path,
    scope: str,
    fact_id: int,
    vec: bytes,
    idempotency_key: str | None,
) -> dict:
    ensure_meta(conn)
    if idempotency_key:
        meta_touch(conn, f"ishtar:idem:{idempotency_key}", str(fact_id))
    else:
        meta_touch(conn, "ishtar:last_write", str(now_ms()))
    conn.execute("COMMIT")
    sync_vector_file(conn, db_path, fact_id, vec)
    row = get_fact_row(conn, fact_id)
    assert row is not None  # just committed
    return fact_item(row, scope)


# ---------------------------------------------------------------------------
# Methods
# ---------------------------------------------------------------------------


def method_health(params: dict) -> dict:
    db_paths = params.get("db_paths") or []
    if params.get("db_path"):
        db_paths = [*db_paths, params["db_path"]]
    dbs: list[dict] = []
    degraded = False
    for raw in db_paths:
        entry: dict = {"path": str(raw), "ok": False}
        path = Path(str(raw))
        try:
            if not path.exists():
                entry["error"] = "missing"
            else:
                conn = read_only_conn(path)
                try:
                    version_row = conn.execute("PRAGMA user_version").fetchone()
                    version = int(version_row[0]) if version_row else 0
                    if version != SCHEMA_VERSION:
                        entry["error"] = f"schema_version {version} != {SCHEMA_VERSION}"
                    else:
                        conn.execute("SELECT COUNT(*) FROM fact").fetchone()
                        conn.execute("SELECT COUNT(*) FROM skill").fetchone()
                        entry["ok"] = True
                finally:
                    conn.close()
        except Exception as exc:
            entry["error"] = str(exc)
        if not entry["ok"]:
            degraded = True
        dbs.append(entry)
    return {
        "ok": not degraded,
        "schema_version": SCHEMA_VERSION,
        "protocol_version": PROTOCOL_VERSION,
        "degraded": degraded,
        "dbs": dbs,
    }


def method_ensure_db(params: dict) -> dict:
    """Create (or open) one scope database with schema v1 (MEM-02).

    Goes through ``write_conn``/``open_db`` so Mem_Gods owns schema
    creation; idempotent and safe to call on an existing database.
    """
    db_path = require_db_path(params)
    existed = db_path.exists()
    conn = write_conn(db_path)
    try:
        return {"ok": True, "created": not existed, "schema_version": SCHEMA_VERSION}
    finally:
        conn.close()


def _recall_with_tier(conn, db_path: Path, scope: str, query: str, budget, tier: str):
    """One mem_gods recall call, probing the vectors-argument variant."""
    budget_value = int(budget) if budget is not None else None
    if _RECALL_TAKES_VECTORS and VectorStore is not None:
        return _mem_recall(
            conn,
            VectorStore(vectors_path_of(db_path)),
            scope,
            query,
            budget_value,
            tier=tier,
        )
    if _RECALL_TAKES_VECTORS:
        raise RpcError(ERR_INTERNAL, "mem_gods recall needs a VectorStore")
    return _mem_recall(conn, scope, query, budget_value, tier=tier)


def method_recall(params: dict) -> dict:
    db_path = require_db_path(params)
    scope = optional_str(params, "scope")
    query = optional_str(params, "query")
    budget = params.get("budget_tokens")
    if budget is not None and not isinstance(budget, (int, float)):
        raise invalid_params("budget_tokens must be a number")
    include_skills = params.get("include_skills", True)
    conn = read_only_conn(db_path)
    try:
        hits = list(_recall_with_tier(conn, db_path, scope, query, budget, "T1"))
        # MEM-02 merge expects T0 agent state ahead of T1 facts/skills.
        # Guarded: a package variant whose T0 call shape differs simply
        # degrades to the T1-only behaviour MEM-01 shipped.
        try:
            t0_hits = _recall_with_tier(conn, db_path, scope, query, budget, "T0")
            hits = [*t0_hits, *hits]
        except Exception as exc:
            log(f"T0 recall failed ({exc!r}); returning T1 hits only")
    finally:
        conn.close()
    items = []
    for hit in hits:
        if not include_skills and hit.kind == "skill":
            continue
        items.append(
            {
                "kind": hit.kind,
                "id": hit.id,
                "text": hit.text,
                "score": hit.score,
                "why": hit.why,
                "tokens": hit.tokens,
                "scope": scope,
            }
        )
    return {
        "items": items,
        "tokens": sum(item["tokens"] for item in items),
        "degraded": False,
    }


def _search_scores(conn: sqlite3.Connection, db_path: Path, query: str) -> dict[int, float]:
    """fact id -> similarity score in [0, 1], best available strategy first."""
    rows = conn.execute(
        "SELECT id, statement FROM fact_current ORDER BY id"
    ).fetchall()
    if not rows:
        return {}
    dims = 1024
    try:
        from mem_gods.vectors import DIMS as _DIMS

        dims = _DIMS
    except Exception:
        pass
    if VectorStore is not None:
        try:
            scanned = VectorStore(vectors_path_of(db_path)).scan(
                encode_text(query), limit=max(len(rows), 1)
            )
            return {fid: max(0.0, 1.0 - dist / dims) for fid, dist in scanned}
        except Exception as exc:
            log(f"vector scan failed ({exc!r}); falling back to token overlap")
    if _scan_pairs is not None and "vec" in fact_columns(conn):
        try:
            full = conn.execute("SELECT id, vec FROM fact_current WHERE vec IS NOT NULL")
            items = [(int(r["id"]), bytes(r["vec"])) for r in full]
            scanned = _scan_pairs(encode_text(query), items, limit=max(len(items), 1))
            return {fid: max(0.0, 1.0 - dist / dims) for fid, dist in scanned}
        except Exception as exc:
            log(f"row-vector scan failed ({exc!r}); falling back to token overlap")
    # Token-overlap fallback (also the path when vectors.bin is empty):
    # rank by shared query words so search still returns sensible results.
    words = {w for w in re.findall(r"[^\W_]+", query.lower(), flags=re.UNICODE) if len(w) >= 2}
    scores: dict[int, float] = {}
    for row in rows:
        text_words = set(re.findall(r"[^\W_]+", row["statement"].lower(), flags=re.UNICODE))
        overlap = len(words & text_words)
        scores[int(row["id"])] = overlap / max(len(words), 1) if words else 0.0
    return scores


def method_search(params: dict) -> dict:
    db_path = require_db_path(params)
    scope = optional_str(params, "scope")
    query = optional_str(params, "query")
    limit = params.get("limit") or 20
    if not isinstance(limit, (int, float)) or int(limit) < 1:
        raise invalid_params("limit must be a positive integer")
    conn = read_only_conn(db_path)
    try:
        scores = _search_scores(conn, db_path, query)
        ranked = sorted(scores.items(), key=lambda kv: (-kv[1], kv[0]))[: int(limit)]
        items = []
        for fact_id, score in ranked:
            row = get_fact_row(conn, fact_id)
            if row is not None:
                items.append(fact_item(row, scope, score=score, why="search"))
    finally:
        conn.close()
    return {"items": items}


def method_get_fact(params: dict) -> dict:
    db_path = require_db_path(params)
    scope = optional_str(params, "scope")
    fact_id = params.get("id")
    if not isinstance(fact_id, int):
        raise invalid_params("id must be an integer")
    conn = read_only_conn(db_path)
    try:
        row = get_fact_row(conn, fact_id)
        return {"item": fact_item(row, scope) if row is not None else None}
    finally:
        conn.close()


def _skill_summary(row: sqlite3.Row) -> dict:
    try:
        trigger_keys = json.loads(row["trigger_keys"] or "[]")
    except (TypeError, ValueError):
        trigger_keys = []
    return {
        "id": row["id"],
        "name": row["name"],
        "trigger_keys": trigger_keys,
        "version": row["version"],
        "retired": row["retired_at"] is not None,
    }


def method_list_skills(params: dict) -> dict:
    db_path = require_db_path(params)
    conn = read_only_conn(db_path)
    try:
        rows = conn.execute(
            "SELECT id, name, trigger_keys, version, retired_at FROM skill ORDER BY id"
        ).fetchall()
        return {"skills": [_skill_summary(row) for row in rows]}
    finally:
        conn.close()


def method_get_skill(params: dict) -> dict:
    db_path = require_db_path(params)
    skill_id = params.get("id")
    if not isinstance(skill_id, int):
        raise invalid_params("id must be an integer")
    conn = read_only_conn(db_path)
    try:
        row = conn.execute("SELECT * FROM skill WHERE id=?", (skill_id,)).fetchone()
        if row is None:
            return {"skill": None, "retired": False}
        skill = _skill_summary(row)
        skill.update(
            {
                "body": row["body"],
                "pattern": row["pattern"],
                "confidence_floor": row["confidence_floor"],
            }
        )
        return {"skill": skill, "retired": skill["retired"]}
    finally:
        conn.close()


def method_remember(params: dict) -> dict:
    db_path = require_db_path(params)
    scope = optional_str(params, "scope")
    statement = validate_statement(params.get("statement"))
    kind = optional_str(params, "kind", "fact") or "fact"
    if len(kind) > 64:
        raise invalid_params("kind is too long (maximum 64 chars)")
    # `source` is accepted for forward compatibility; human writes through
    # ISHTAR are always direct fact inserts, never extractor output.
    idempotency_key = optional_str(params, "idempotency_key") or None

    conn = write_conn(db_path)
    try:
        replay = idempotent_fact(conn, idempotency_key)
        if replay is not None:
            return {"item": fact_item(replay, scope), "created": False}
        conn.execute("BEGIN IMMEDIATE")
        try:
            normalized = normalize(statement)
            for row in conn.execute(
                "SELECT id, statement FROM fact WHERE tx_to IS NULL ORDER BY id"
            ):
                if normalize(row["statement"]) == normalized:
                    conn.execute("ROLLBACK")
                    return {"item": fact_item(get_fact_row(conn, int(row["id"])), scope), "created": False}  # type: ignore[arg-type]
            fact_id, vec = insert_fact(conn, statement, kind)
            item = finish_write(conn, db_path, scope, fact_id, vec, idempotency_key)
            return {"item": item, "created": True}
        except BaseException:
            try:
                conn.execute("ROLLBACK")
            except sqlite3.Error:
                pass
            raise
    finally:
        conn.close()


def method_correct(params: dict) -> dict:
    db_path = require_db_path(params)
    scope = optional_str(params, "scope")
    statement = validate_statement(params.get("statement"))
    old_id = params.get("old_id")
    if not isinstance(old_id, int):
        raise invalid_params("old_id must be an integer")
    idempotency_key = optional_str(params, "idempotency_key") or None

    conn = write_conn(db_path)
    try:
        replay = idempotent_fact(conn, idempotency_key)
        if replay is not None:
            return {"item": fact_item(replay, scope), "outcome": "replayed"}
        if get_fact_row(conn, old_id) is None:
            raise RpcError(ERR_NOT_FOUND, f"fact {old_id} not found")
        # apply_correction owns its BEGIN IMMEDIATE, so insert + commit the
        # challenger first, then let supersede retire/tension the old fact
        # in its own transaction. A human correction (source="human",
        # confidence=1.0) always retires and closes the world clock.
        conn.execute("BEGIN IMMEDIATE")
        try:
            fact_id, vec = insert_fact(conn, statement, "fact", contradicts=old_id)
            item = finish_write(conn, db_path, scope, fact_id, vec, idempotency_key)
        except BaseException:
            try:
                conn.execute("ROLLBACK")
            except sqlite3.Error:
                pass
            raise
        try:
            outcome = _supersede_mod.apply_correction(conn, old_id, fact_id, "human", 1.0)
        except Exception as exc:
            # The new fact is committed but unlinked; surface the failure so
            # the caller (audited, idempotent) can retry the correction.
            raise RpcError(ERR_INTERNAL, f"correction link failed: {exc}") from exc
        return {"item": item, "outcome": outcome}
    finally:
        conn.close()


def method_reverse(params: dict) -> dict:
    db_path = require_db_path(params)
    fact_id = params.get("fact_id")
    if not isinstance(fact_id, int):
        raise invalid_params("fact_id must be an integer")
    conn = write_conn(db_path)
    try:
        if get_fact_row(conn, fact_id) is None:
            raise RpcError(ERR_NOT_FOUND, f"fact {fact_id} not found")
        _supersede_mod.reverse(conn, fact_id)  # owns its transaction
        ensure_meta(conn)
        meta_touch(conn, "ishtar:last_write", str(now_ms()))
        return {"ok": True}
    finally:
        conn.close()


def method_archive(params: dict) -> dict:
    db_path = require_db_path(params)
    fact_id = params.get("fact_id")
    if not isinstance(fact_id, int):
        raise invalid_params("fact_id must be an integer")
    conn = write_conn(db_path)
    try:
        if get_fact_row(conn, fact_id) is None:
            raise RpcError(ERR_NOT_FOUND, f"fact {fact_id} not found")
        conn.execute("BEGIN IMMEDIATE")
        try:
            conn.execute(
                "UPDATE fact SET tx_to=? WHERE id=? AND tx_to IS NULL",
                (now_ms(), fact_id),
            )
            ensure_meta(conn)
            meta_touch(conn, "ishtar:last_write", str(now_ms()))
            conn.execute("COMMIT")
        except BaseException:
            try:
                conn.execute("ROLLBACK")
            except sqlite3.Error:
                pass
            raise
        return {"ok": True}
    finally:
        conn.close()


METHODS = {
    "health": method_health,
    "ensure_db": method_ensure_db,
    "recall": method_recall,
    "search": method_search,
    "get_fact": method_get_fact,
    "list_skills": method_list_skills,
    "get_skill": method_get_skill,
    "remember": method_remember,
    "correct": method_correct,
    "reverse": method_reverse,
    "archive": method_archive,
}


def handle(request: dict) -> tuple[dict | None, bool]:
    """Return (response, should_exit)."""
    req_id = request.get("id")
    method = request.get("method")
    params = request.get("params") or {}
    if not isinstance(params, dict):
        raise invalid_params("params must be an object")
    if method == "shutdown":
        return {"ok": True}, True
    handler = METHODS.get(str(method))
    if handler is None:
        raise RpcError(ERR_METHOD_NOT_FOUND, f"unknown method {method!r}")
    result = handler(params)
    return result, False


def write_response(req_id, result: dict | None, error: dict | None) -> None:
    response: dict = {"jsonrpc": "2.0", "id": req_id}
    if error is not None:
        response["error"] = error
    else:
        response["result"] = result
    sys.stdout.write(json.dumps(response) + "\n")
    sys.stdout.flush()


def main() -> int:
    log(f"ready protocol={PROTOCOL_VERSION} schema={SCHEMA_VERSION}")
    should_exit = False
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            write_response(None, None, {"code": ERR_PARSE, "message": "parse error"})
            continue
        if not isinstance(request, dict) or "method" not in request:
            write_response(
                request.get("id") if isinstance(request, dict) else None,
                None,
                {"code": ERR_INVALID_REQUEST, "message": "invalid request"},
            )
            continue
        req_id = request.get("id")
        try:
            result, should_exit = handle(request)
            write_response(req_id, result, None)
        except RpcError as exc:
            write_response(req_id, None, {"code": exc.code, "message": exc.message})
        except Exception:  # never leak a traceback onto stdout
            log("unhandled error:\n" + traceback.format_exc())
            write_response(
                req_id, None, {"code": ERR_INTERNAL, "message": "internal error"}
            )
        if should_exit:
            break
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
