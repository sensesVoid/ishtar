// Deterministic fake OpenCode server for the Playwright chat spec
// (COR-04). Implements just the wire surface the ISHTAR gateway adapter
// (ishtar-models) uses: info, providers, models, sessions, prompts,
// interrupts, the message projection, and the normalized SSE event
// stream. No dependencies; run with `node e2e/fake-opencode.mjs`.
//
// Behaviour:
// - a normal prompt streams "Hello from ISHTAR" in two deltas;
// - a prompt containing "long" streams a partial reply and then waits
//   until interrupted (the e2e Stop step);
// - re-prompting that long text (the retry) streams a full recovery;
// - a composed OpenUI prompt (contains "<ishtar_rules>", GUI-06) streams
//   a valid dashboard in three chunks — or, when the request carries
//   "malformed-openui-trigger", an invalid unknown-component source the
//   server must reject at validation.

import { createServer } from "node:http";

const port = Number(process.env.FAKE_OPENCODE_PORT ?? "4099");
const host = "127.0.0.1";

const providers = [
  {
    id: "fake",
    name: "Fake Gateway",
    activation: "enabled",
    models: [{ id: "fast" }, { id: "smart" }],
  },
];

const models = [
  {
    id: "fake/fast",
    providerID: "fake",
    modelID: "fast",
    name: "Fake Fast",
    capabilities: { tools: true },
    enabled: true,
    limit: { context: 128000, output: 8192 },
  },
  {
    id: "fake/smart",
    providerID: "fake",
    modelID: "smart",
    name: "Fake Smart",
    capabilities: { tools: true },
    enabled: true,
    limit: { context: 200000, output: 16384 },
  },
];

const OPENUI_DASHBOARD = [
  'root = Stack([title, metrics, chart, table, refresh], "md")',
  'title = Text("Project overview", "h1", "default")',
  'metrics = Grid([m1, m2], 2, "md")',
  'm1 = Metric("Projects", "3", "+1", "up")',
  'm2 = Metric("Artifacts", "12")',
  'chart = Chart("bar", ["md", "csv", "json"], [{name: "count", values: [4, 2, 1]}], 240)',
  'table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "size", label: "Size", format: "number"}, {key: "region", label: "Region"}], [{name: "plan.md", size: 120, region: "EMEA"}, {name: "notes.md", size: 40, region: "APAC"}], ["FilterTable", "ExportTable"])',
  'refresh = Button("Refresh", @RefreshData("projects.summary"))',
].join("\n");

const OPENUI_INVALID = ['root = Stack([x], "md")', 'x = Widget("hi")'].join("\n");

const clients = new Set();
const sessions = new Map();
let lastPromptText = "";
let sessionCounter = 0;
let messageCounter = 0;
let eventCounter = 0;
let clock = Date.now();

function now() {
  clock += 1;
  return clock;
}

function sendJson(res, status, body, extraHeaders = {}) {
  const payload = JSON.stringify(body);
  res.writeHead(status, {
    "content-type": "application/json",
    "content-length": Buffer.byteLength(payload),
    ...extraHeaders,
  });
  res.end(payload);
}

function readBody(req) {
  return new Promise((resolve) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const text = Buffer.concat(chunks).toString("utf8");
      try {
        resolve(text ? JSON.parse(text) : {});
      } catch {
        resolve({});
      }
    });
  });
}

function emit(type, data) {
  eventCounter += 1;
  const frame = `data: ${JSON.stringify({ id: `evt_${eventCounter}`, type, data })}\n\n`;
  for (const client of clients) {
    client.write(frame);
  }
}

function schedule(turn, delayMs, fn) {
  const timer = setTimeout(fn, delayMs);
  turn.timers.push(timer);
}

function startTurn(session, text, promptModel) {
  const model = promptModel ??
    session.model ?? { id: "fast", providerID: "fake" };
  messageCounter += 1;
  const assistantId = `msg_asst_${messageCounter}`;
  const assistant = {
    id: assistantId,
    type: "assistant",
    model: { id: model.id, providerID: model.providerID },
    content: [{ type: "text", text: "" }],
    time: { created: now(), completed: null },
  };
  session.messages.push(assistant);

  const isLong = text.includes("long");
  // Recovery only when this long text is re-prompted after an interrupt.
  const isRecovery = isLong && session.sawInterrupt === true;
  if (isRecovery) {
    session.sawInterrupt = false;
  }
  const base = { sessionID: session.id, assistantMessageID: assistantId, model };

  const turn = { timers: [], interrupted: false };
  session.activeTurn = turn;

  const delta = (chunk, at) =>
    schedule(turn, at, () => {
      if (turn.interrupted) return;
      assistant.content[0].text += chunk;
      emit("session.text.delta", { ...base, ordinal: 0, delta: chunk });
    });
  const finish = (at) =>
    schedule(turn, at, () => {
      if (turn.interrupted) return;
      assistant.time.completed = now();
      emit("session.text.ended", {
        ...base,
        ordinal: 0,
        text: assistant.content[0].text,
      });
      emit("session.execution.succeeded", { sessionID: session.id });
      session.activeTurn = null;
    });

  emit("session.execution.started", { sessionID: session.id });
  emit("session.text.started", { ...base, ordinal: 0 });

  const isOpenUi = text.includes("<ishtar_rules>");
  if (isOpenUi) {
    const source = text.includes("malformed-openui-trigger")
      ? OPENUI_INVALID
      : OPENUI_DASHBOARD;
    const lines = source.split("\n");
    const chunks = [
      lines.slice(0, 2).join("\n") + "\n",
      lines.slice(2, 5).join("\n") + "\n",
      lines.slice(5).join("\n"),
    ];
    delta(chunks[0], 150);
    delta(chunks[1], 350);
    delta(chunks[2], 550);
    finish(700);
  } else if (isRecovery) {
    delta("Recovered ", 150);
    delta("after retry.", 300);
    finish(400);
  } else if (isLong) {
    delta("Working on it…", 200);
    // No terminal event: the turn hangs until the e2e presses Stop.
  } else {
    delta("Hello ", 150);
    delta("from ISHTAR", 350);
    finish(450);
  }
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url ?? "/", `http://${host}:${port}`);
  const path = url.pathname;

  if (req.method === "GET" && path === "/health") {
    return sendJson(res, 200, { ok: true });
  }
  if (req.method === "GET" && path === "/api/info") {
    return sendJson(res, 200, { version: "2.4.3-fake", urls: [] });
  }
  if (req.method === "GET" && path === "/api/provider") {
    return sendJson(res, 200, { data: providers });
  }
  if (req.method === "GET" && path === "/api/model") {
    return sendJson(res, 200, { data: models });
  }
  if (req.method === "GET" && path === "/api/event") {
    res.writeHead(200, {
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
      connection: "keep-alive",
    });
    res.write(": connected\n\n");
    clients.add(res);
    const heartbeat = setInterval(() => res.write(": heartbeat\n\n"), 15000);
    req.on("close", () => {
      clearInterval(heartbeat);
      clients.delete(res);
    });
    return;
  }

  // COR-05 project-context entries (PUT …/instructions/entries/{key}),
  // plus a fake-only debug read so the Phase 1 gate demo can prove the
  // entries landed on the OpenCode session.
  const instructionsMatch = path.match(
    /^\/api\/experimental\/session\/([^/]+)\/instructions\/entries\/([^/]+)$/,
  );
  if (req.method === "PUT" && instructionsMatch) {
    const body = await readBody(req);
    const session = sessions.get(decodeURIComponent(instructionsMatch[1]));
    if (!session) {
      return sendJson(res, 404, { error: "session not found" });
    }
    session.instructions[decodeURIComponent(instructionsMatch[2])] = body.value ?? "";
    res.writeHead(204);
    return res.end();
  }
  // GUI-06 e2e/gate diagnostics: total prompts seen (replay must not
  // add to it) and the last prompt text (proves registry composition).
  if (req.method === "GET" && path === "/debug/prompt-count") {
    let total = 0;
    for (const s of sessions.values()) total += s.promptCount;
    return sendJson(res, 200, { total });
  }
  if (req.method === "GET" && path === "/debug/last-prompt") {
    return sendJson(res, 200, { text: lastPromptText });
  }

  const debugMatch = path.match(/^\/debug\/sessions\/([^/]+)\/instructions$/);
  if (req.method === "GET" && debugMatch) {
    const session = sessions.get(decodeURIComponent(debugMatch[1]));
    if (!session) {
      return sendJson(res, 404, { error: "session not found" });
    }
    return sendJson(res, 200, { data: session.instructions });
  }

  const sessionMatch = path.match(/^\/api\/session\/([^/]+)(\/.*)?$/);
  if (sessionMatch) {
    const sessionId = decodeURIComponent(sessionMatch[1]);
    const rest = sessionMatch[2] ?? "";

    if (req.method === "POST" && rest === "") {
      // Not reachable (create is POST /api/session), kept for clarity.
      return sendJson(res, 404, { error: "not found" });
    }

    const session = sessions.get(sessionId);
    if (!session) {
      return sendJson(res, 404, { error: "session not found" });
    }

    if (req.method === "GET" && rest === "/message") {
      return sendJson(res, 200, { data: session.messages });
    }
    if (req.method === "POST" && rest === "/prompt") {
      const body = await readBody(req);
      session.promptCount += 1;
      const text = String(body.text ?? "");
      lastPromptText = text;
      // COR-07 failure triggers: deterministic upstream failures the UI
      // must map onto stable codes (429 + Retry-After, 503 unavailable).
      if (text.includes("rate-limit-trigger")) {
        return sendJson(res, 429, { error: "slow down" }, { "retry-after": "7" });
      }
      if (text.includes("provider-unavailable-trigger")) {
        return sendJson(res, 503, { error: "provider down" });
      }
      session.messages.push({
        id: String(body.id ?? `msg_user_${session.promptCount}`),
        type: "user",
        payload: { text },
        time: { created: now() },
      });
      startTurn(session, text, body.model ?? null);
      return sendJson(res, 200, {
        data: { id: String(body.id ?? ""), sessionID: session.id },
      });
    }
    if (req.method === "POST" && rest === "/interrupt") {
      await readBody(req);
      const turn = session.activeTurn;
      if (turn) {
        turn.interrupted = true;
        session.sawInterrupt = true;
        for (const timer of turn.timers) clearTimeout(timer);
        session.activeTurn = null;
        emit("session.execution.interrupted", { sessionID: session.id });
      }
      return sendJson(res, 200, {});
    }
    if (req.method === "PATCH") {
      await readBody(req);
      return sendJson(res, 200, {});
    }
    return sendJson(res, 404, { error: "not found" });
  }

  if (req.method === "POST" && path === "/api/session") {
    const body = await readBody(req);
    sessionCounter += 1;
    // Unique across restarts: the dev DB persists sessions from earlier
    // runs, and ISHTAR rejects a duplicate OpenCode session mapping.
    const id = `ses_fake_${process.pid}_${sessionCounter}`;
    sessions.set(id, {
      id,
      title: body.title ?? null,
      model: body.model ?? null,
      messages: [],
      promptCount: 0,
      activeTurn: null,
      sawInterrupt: false,
      instructions: {},
    });
    return sendJson(res, 200, {
      data: { id, title: body.title ?? null, model: body.model ?? null },
    });
  }

  return sendJson(res, 404, { error: "not found" });
});

server.listen(port, host, () => {
  console.log(`fake-opencode listening on http://${host}:${port}`);
});
