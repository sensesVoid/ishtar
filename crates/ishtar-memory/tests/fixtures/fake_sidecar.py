#!/usr/bin/env python3
"""Fake Mem_Gods sidecar for contract tests (MEM-01).

Speaks the same newline-delimited JSON-RPC 2.0 protocol as
``integrations/mem-gods/sidecar.py`` but with canned answers, so CI never
needs the real ``mem_gods`` package. Each request is handled on its own
thread so a hung request ("__hang__") does not block later calls.

Scripted behaviours, keyed on the ``query`` param:
  "__hang__"      sleep 30 s before responding (timeout tests)
  "__malformed__" write a non-JSON line instead of a response
  "__crash__"     exit the process immediately without responding
  "__multi__"     scope-aware multi-item recall for merge tests (MEM-02)
  "__fail_project__" / "__fail_global__" / "__fail_both__"
                  RPC-error recalls for degradation tests (MEM-02)
  DB file starting with ``GARBAGE!`` (or a directory in its place)
                  corrupted scope database: health fails that DB and
                  DB-backed methods error (MEM-06)
"""

import json
import os
import sys
import threading
import time
from pathlib import Path

PROTOCOL_VERSION = 1
SCHEMA_VERSION = 1

_lock = threading.Lock()
_file_lock = threading.Lock()

ITEM = {
    "kind": "fact",
    "id": 1,
    "text": "fake fact about deploys",
    "statement": "fake fact about deploys",
    "score": 0.9,
    "why": "T1:ham=12",
    "tokens": 5,
    "scope": "global",
    "episode_id": None,
    "subject": None,
    "predicate": None,
    "object": None,
    "salience": None,
    "valid_from": 1000,
    "valid_to": None,
    "tx_from": 1000,
    "tx_to": None,
    "contradicts": None,
    "superseded_by": None,
}

SKILL = {
    "id": 7,
    "name": "deploy",
    "body": "Run the deploy checklist.",
    "pattern": "procedure",
    "confidence_floor": 0.6,
    "trigger_keys": ["deploy"],
    "version": 3,
    "retired": False,
}


def _write_line(line: str) -> None:
    with _lock:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()


def _send(req_id, result=None, error=None) -> None:
    response = {"jsonrpc": "2.0", "id": req_id}
    if error is not None:
        response["error"] = error
    else:
        response["result"] = result
    _write_line(json.dumps(response))


def _corrupt_head(path) -> bool:
    """True when `path` exists but is not a readable database file.

    MEM-06 scripting: a directory in place of the DB file, or a file
    starting with the bytes ``GARBAGE!``, simulates a corrupted scope
    database — health reports it and every DB-backed method fails the
    way SQLite fails on a non-database file.
    """
    try:
        if not path.exists():
            return False
        if not path.is_file():
            return True
        with path.open("rb") as handle:
            return handle.read(8) == b"GARBAGE!"
    except OSError:
        return False


def _health(params):
    dbs = []
    degraded = False
    for raw in params.get("db_paths") or []:
        path = Path(str(raw))
        entry = {"path": str(raw), "ok": False}
        if not path.exists():
            entry["error"] = "missing"
        elif not path.is_file():
            entry["error"] = "unreadable"
        elif _corrupt_head(path):
            entry["error"] = "file is not a database"
        else:
            entry["ok"] = True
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


def _multi_items(scope):
    def make(kind, item_id, text, score, why):
        return dict(
            ITEM,
            kind=kind,
            id=item_id,
            text=text,
            statement=text,
            score=score,
            why=why,
            tokens=10,
            scope=scope,
        )

    if str(scope).startswith("project"):
        return [
            make("fact", 10, "project fact low", 0.2, "T1"),
            make("fact", 11, "project fact high", 0.9, "T1"),
            # Duplicate (scope, kind, id) of the first project fact.
            make("fact", 10, "project fact low duplicate", 0.2, "T1"),
        ]
    return [
        make("fact", 2, "global fact", 0.95, "T1:ham=9"),
        make("skill", 7, "deploy skill", 0.99, "T1:trigger=deploy"),
        make("agent", 1, "global identity", 0.5, "T0:identity"),
    ]


def _result_for(method, params):
    if method == "health":
        return _health(params)
    if method == "ensure_db":
        path = Path(str(params.get("db_path", "")))
        with _file_lock:
            existed = path.exists()
            if not existed:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
        return {"ok": True, "created": not existed, "schema_version": SCHEMA_VERSION}
    if method == "recall" and params.get("query") == "__multi__":
        items = _multi_items(params.get("scope", "global"))
        return {
            "items": items,
            "tokens": sum(item["tokens"] for item in items),
            "degraded": False,
        }
    if method == "recall":
        item = dict(ITEM, scope=params.get("scope", "global"))
        return {"items": [item], "tokens": item["tokens"], "degraded": False}
    if method == "search":
        item = dict(ITEM, scope=params.get("scope", "global"), why="search")
        return {"items": [item]}
    if method == "get_fact":
        if params.get("id") == 999:
            return {"item": None}
        return {"item": dict(ITEM, id=params.get("id", 1), scope=params.get("scope", "global"))}
    if method == "list_skills":
        return {
            "skills": [
                {
                    "id": SKILL["id"],
                    "name": SKILL["name"],
                    "trigger_keys": SKILL["trigger_keys"],
                    "version": SKILL["version"],
                    "retired": False,
                },
                {
                    "id": 8,
                    "name": "old-skill",
                    "trigger_keys": ["legacy"],
                    "version": 1,
                    "retired": True,
                },
            ]
        }
    if method == "get_skill":
        if params.get("id") == SKILL["id"]:
            return {"skill": dict(SKILL), "retired": False}
        return {"skill": None, "retired": False}
    if method == "remember":
        return {"item": dict(ITEM, id=42, text=params.get("statement", ITEM["text"])), "created": True}
    if method == "correct":
        return {"item": dict(ITEM, id=43, text=params.get("statement", ITEM["text"])), "outcome": "corrected"}
    if method in ("reverse", "archive"):
        return {"ok": True}
    return None


def _handle(request):
    req_id = request.get("id")
    method = request.get("method")
    params = request.get("params") or {}
    query = params.get("query")
    if method == "shutdown":
        _send(req_id, {"ok": True})
        os._exit(0)
    if query == "__crash__":
        os._exit(3)
    if query == "__hang__":
        time.sleep(30)
        return
    if query == "__malformed__":
        _write_line("this is not json {{{")
        return
    scope = str(params.get("scope", ""))
    fail_queries = {
        "__fail_both__": True,
        "__fail_project__": scope.startswith("project"),
        "__fail_global__": scope == "global",
    }
    if fail_queries.get(query):
        _send(req_id, error={"code": -32603, "message": f"scripted recall failure for {scope}"})
        return
    if method not in ("health", "shutdown"):
        raw_db = params.get("db_path")
        if raw_db and _corrupt_head(Path(str(raw_db))):
            _send(
                req_id,
                error={"code": -32603, "message": "file is not a database"},
            )
            return
    result = _result_for(method, params)
    if result is None:
        _send(req_id, error={"code": -32601, "message": f"unknown method {method!r}"})
        return
    _send(req_id, result)


def main() -> int:
    print("[fake-sidecar] ready", file=sys.stderr, flush=True)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        threading.Thread(target=_handle, args=(request,), daemon=True).start()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
