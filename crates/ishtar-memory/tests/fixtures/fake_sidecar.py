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


def _health(params):
    dbs = []
    degraded = False
    for raw in params.get("db_paths") or []:
        ok = Path(str(raw)).exists()
        entry = {"path": str(raw), "ok": ok}
        if not ok:
            entry["error"] = "missing"
            degraded = True
        dbs.append(entry)
    return {
        "ok": not degraded,
        "schema_version": SCHEMA_VERSION,
        "protocol_version": PROTOCOL_VERSION,
        "degraded": degraded,
        "dbs": dbs,
    }


def _result_for(method, params):
    if method == "health":
        return _health(params)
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
