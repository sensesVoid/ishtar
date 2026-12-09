/**
 * Dry-run evaluation results (EXT-01): per-case base/proposed
 * outcomes plus summary metrics. The report is parsed defensively
 * and only allowlisted fields are rendered — unknown keys (for
 * example a malicious `permissions` payload) are ignored, and
 * execution tokens are never rendered. Missing token/cost metrics
 * display as an em dash: the server reports them as `null` when the
 * gateway does not measure them.
 */

export interface EvalResultsProps {
  /** The stored evaluation report (`improvement.eval`), untrusted shape. */
  report: unknown;
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (value == null || typeof value !== "object" || Array.isArray(value)) {
    return null;
  }
  return value as Record<string, unknown>;
}

function asNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function asText(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function formatRate(value: unknown): string {
  const rate = asNumber(value);
  if (rate == null) return "—";
  const percent = rate <= 1 ? rate * 100 : rate;
  return `${Math.round(percent)}%`;
}

function formatMetric(value: unknown): string {
  const number = asNumber(value);
  if (number == null) return "—";
  return String(number);
}

function formatLatency(summary: Record<string, unknown>): string {
  const latency = asNumber(summary.latency_ms) ?? asNumber(summary.latency);
  if (latency == null) return "—";
  return `${Math.round(latency)} ms`;
}

interface EvalCaseResult {
  key: string;
  name: string;
  basePassed: boolean;
  proposedPassed: boolean;
  baseOutput: string;
  proposedOutput: string;
  baseError: string;
  proposedError: string;
  reason: string;
}

function parseCase(raw: unknown, index: number): EvalCaseResult | null {
  const record = asRecord(raw);
  if (!record) return null;
  return {
    key: asText(record.id) || `case-${index}`,
    name: asText(record.name) || asText(record.id) || `Case ${index + 1}`,
    basePassed: record.base_passed === true,
    proposedPassed: record.proposed_passed === true || record.passed === true,
    baseOutput: asText(record.base_output),
    proposedOutput: asText(record.proposed_output ?? record.output),
    baseError: asText(record.base_error),
    proposedError: asText(record.proposed_error ?? record.error),
    reason: asText(record.reason),
  };
}

/** Render one stored dry-run evaluation report. */
export function EvalResults({ report }: EvalResultsProps) {
  const record = asRecord(report);
  if (!record) {
    return <p className="text-sm text-muted-foreground">No evaluation results yet.</p>;
  }
  const summary = asRecord(record.summary) ?? {};
  const rawCases = record.per_case ?? record.cases;
  const cases = (Array.isArray(rawCases) ? rawCases : [])
    .map(parseCase)
    .filter((c): c is EvalCaseResult => c != null);
  const total = asNumber(summary.cases) ?? asNumber(summary.total) ?? cases.length;

  return (
    <div data-testid="eval-results" className="space-y-2">
      <p className="text-sm font-medium">Evaluation</p>
      <dl className="grid grid-cols-2 gap-x-4 gap-y-1 text-sm sm:grid-cols-3">
        <div>
          <dt className="text-muted-foreground">Pass rate</dt>
          <dd data-testid="eval-pass-rate">{formatRate(summary.pass_rate)}</dd>
        </div>
        <div>
          <dt className="text-muted-foreground">Base pass rate</dt>
          <dd data-testid="eval-base-pass-rate">{formatRate(summary.base_pass_rate)}</dd>
        </div>
        <div>
          <dt className="text-muted-foreground">Cases</dt>
          <dd>{total}</dd>
        </div>
        <div>
          <dt className="text-muted-foreground">Average tool calls</dt>
          <dd>{formatMetric(summary.average_tool_calls)}</dd>
        </div>
        <div>
          <dt className="text-muted-foreground">Tokens</dt>
          <dd>{formatMetric(summary.tokens)}</dd>
        </div>
        <div>
          <dt className="text-muted-foreground">Latency</dt>
          <dd>{formatLatency(summary)}</dd>
        </div>
        <div>
          <dt className="text-muted-foreground">Cost</dt>
          <dd>{formatMetric(summary.cost)}</dd>
        </div>
      </dl>
      <p className="text-xs text-muted-foreground">
        Dry-run only — no tools were called and nothing was applied.
      </p>
      {cases.length === 0 ? (
        <p className="text-sm text-muted-foreground">No per-case results.</p>
      ) : (
        <ul className="divide-y">
          {cases.map((c) => (
            <li key={c.key} data-testid="eval-case" className="space-y-1 py-2 text-sm">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{c.name}</span>
                <span data-testid="eval-base-result">
                  Base: {c.basePassed ? "passed" : "failed"}
                </span>
                <span data-testid="eval-proposed-result">
                  Proposed: {c.proposedPassed ? "passed" : "failed"}
                </span>
              </div>
              {c.baseOutput ? (
                <div>
                  <p className="text-xs text-muted-foreground">Base output</p>
                  <pre className="whitespace-pre-wrap break-words text-xs">{c.baseOutput}</pre>
                </div>
              ) : null}
              {c.proposedOutput ? (
                <div>
                  <p className="text-xs text-muted-foreground">Proposed output</p>
                  <pre className="whitespace-pre-wrap break-words text-xs">{c.proposedOutput}</pre>
                </div>
              ) : null}
              {c.baseError ? (
                <p className="text-xs text-destructive">Base error: {c.baseError}</p>
              ) : null}
              {c.proposedError ? (
                <p className="text-xs text-destructive">Proposed error: {c.proposedError}</p>
              ) : null}
              {c.reason ? <p className="text-xs text-muted-foreground">{c.reason}</p> : null}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
