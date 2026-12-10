#!/usr/bin/env node
// EXT-06 load test: sustained concurrent API traffic against a
// SCRATCH instance only.
//
// Defaults mirror the Phase 6 target: 20 concurrent users for
// 5 minutes. Each worker loops GETs on --route (default
// /api/v1/tasks) until the deadline. Optional modes:
//   --create-tasks --agent-id <uuid>
//     POST /api/v1/tasks with a unique Idempotency-Key per attempt;
//     a task id returned twice for two distinct keys is a duplicate.
//   --sse
//     Also hold one GET /api/v1/events stream (?token=...) open for
//     the whole run; a close before the deadline/abort is a dropped
//     stream failure, frames are counted, bodies never printed.
//
// Exits non-zero on: any 5xx (or > --max-errors total errors), any
// duplicate task id, a dropped SSE stream, or RSS growth beyond
// --max-memory-growth-mb. Tokens are read from --token or
// ISHTAR_AUTH_TOKEN and are never printed.
//
// Usage:
//   node scripts/load-test.js --base-url http://127.0.0.1:3001 \
//     --duration-seconds 10 --concurrent-users 4 --sse
'use strict';

function parseArgs(argv) {
  const args = {
    baseUrl: 'http://127.0.0.1:3001',
    token: process.env.ISHTAR_AUTH_TOKEN || '',
    durationSeconds: 300,
    concurrentUsers: 20,
    route: '/api/v1/tasks',
    maxErrors: 0,
    maxMemoryGrowthMb: 512,
    createTasks: false,
    agentId: '',
    sse: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) throw new Error(`missing value for ${a}`);
      return argv[++i];
    };
    switch (a) {
      case '--base-url': args.baseUrl = next().replace(/\/$/, ''); break;
      case '--token': args.token = next(); break;
      case '--duration-seconds': args.durationSeconds = Number(next()); break;
      case '--concurrent-users': args.concurrentUsers = Number(next()); break;
      case '--route': args.route = next(); break;
      case '--max-errors': args.maxErrors = Number(next()); break;
      case '--max-memory-growth-mb': args.maxMemoryGrowthMb = Number(next()); break;
      case '--agent-id': args.agentId = next(); break;
      case '--create-tasks': args.createTasks = true; break;
      case '--sse': args.sse = true; break;
      case '--help': case '-h':
        console.log('node scripts/load-test.js [--base-url URL] [--duration-seconds N] [--concurrent-users N] [--route PATH] [--create-tasks --agent-id UUID] [--sse] [--max-errors N]');
        process.exit(0);
        break;
      default: throw new Error(`unknown argument: ${a}`);
    }
  }
  return args;
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (!args.token) throw new Error('no token: pass --token or set ISHTAR_AUTH_TOKEN');
  if (!Number.isFinite(args.durationSeconds) || args.durationSeconds <= 0) throw new Error('--duration-seconds must be > 0');
  if (!Number.isFinite(args.concurrentUsers) || args.concurrentUsers < 1) throw new Error('--concurrent-users must be >= 1');
  if (args.createTasks && !args.agentId) throw new Error('--create-tasks requires --agent-id');

  const headers = { Authorization: `Bearer ${args.token}`, Accept: 'application/json' };
  const deadline = Date.now() + args.durationSeconds * 1000;
  const runId = `${Date.now().toString(36)}-${Math.floor(Math.random() * 1e6)}`;
  const stats = {
    requests: 0, ok: 0, errors: 0, serverErrors: 0,
    statuses: {}, duplicates: 0, sseFrames: 0, sseDropped: false,
  };
  const seenTaskIds = new Set();
  const startRss = process.memoryUsage().rss;

  const abort = new AbortController();
  let ssePromise = null;
  if (args.sse) {
    ssePromise = (async () => {
      try {
        const url = `${args.baseUrl}/api/v1/events?token=${encodeURIComponent(args.token)}`;
        const res = await fetch(url, { headers: { Accept: 'text/event-stream' }, signal: abort.signal });
        if (!res.ok || !res.body) { stats.sseDropped = true; return; }
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buf = '';
        for (;;) {
          const { done, value } = await reader.read();
          if (done) {
            if (!abort.signal.aborted) stats.sseDropped = true;
            return;
          }
          buf += decoder.decode(value, { stream: true });
          let idx;
          while ((idx = buf.indexOf('\n\n')) >= 0) { buf = buf.slice(idx + 2); stats.sseFrames++; }
        }
      } catch {
        if (!abort.signal.aborted) stats.sseDropped = true;
      }
    })();
  }

  async function worker(userIndex) {
    let iteration = 0;
    while (Date.now() < deadline) {
      iteration++;
      try {
        let res;
        if (args.createTasks) {
          res = await fetch(`${args.baseUrl}/api/v1/tasks`, {
            method: 'POST',
            headers: {
              ...headers,
              'Content-Type': 'application/json',
              'Idempotency-Key': `ext06-load-${runId}-${userIndex}-${iteration}`,
            },
            body: JSON.stringify({ agent_id: args.agentId, objective: `ext06 load ${runId} user ${userIndex} iter ${iteration}` }),
          });
          const body = await res.json().catch(() => null);
          const id = body && body.id;
          if (res.ok && id) {
            if (seenTaskIds.has(id)) stats.duplicates++;
            seenTaskIds.add(id);
          }
        } else {
          res = await fetch(`${args.baseUrl}${args.route}`, { headers });
          // Drain the body so the connection can be reused; contents
          // are never logged (they may contain user data).
          await res.arrayBuffer().catch(() => null);
        }
        stats.requests++;
        stats.statuses[res.status] = (stats.statuses[res.status] || 0) + 1;
        if (res.status >= 500) stats.serverErrors++;
        if (res.ok) stats.ok++; else stats.errors++;
      } catch {
        stats.requests++;
        stats.errors++;
      }
    }
  }

  await Promise.all(Array.from({ length: args.concurrentUsers }, (_, i) => worker(i)));
  abort.abort();
  if (ssePromise) await ssePromise;

  const growthMb = (process.memoryUsage().rss - startRss) / (1024 * 1024);
  const report = { ...stats, durationSeconds: args.durationSeconds, users: args.concurrentUsers, rssGrowthMb: Math.round(growthMb * 10) / 10 };
  console.log(JSON.stringify(report));

  const failed =
    stats.serverErrors > 0 ||
    stats.errors > args.maxErrors ||
    stats.duplicates > 0 ||
    stats.sseDropped ||
    growthMb > args.maxMemoryGrowthMb;
  if (failed) {
    console.error('load test FAILED (see report above)');
    process.exit(1);
  }
  console.log('load test passed');
}

main().catch((error) => {
  console.error(`load test error: ${error.message}`);
  process.exit(2);
});
