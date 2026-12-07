import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import {
  archiveMemory,
  correctMemory,
  getMemory,
  newIdempotencyKey,
  reverseMemory,
  type CorrectMemoryResult,
} from "@/features/memory/api";
import { MemoryErrorBanner } from "@/features/memory/MemoryList";
import {
  formatUnixMs,
  isMemoryRetired,
  memoryStatement,
  type MemoryItem,
} from "@/features/memory/types";

/**
 * Friendly copy for write failures. Until MEM-05 lands, the write routes
 * do not exist, so a 404/405 there means "backend not available yet" —
 * surface that honestly instead of a raw envelope message.
 */
function writeErrorMessage(error: unknown): string {
  if (error instanceof Error) {
    const status = (error as { status?: number }).status;
    if (status === 404 || status === 405) {
      return "Memory writes are not available yet (MEM-05 backend pending). Nothing was changed.";
    }
    if (status === 503) {
      return "Memory is unavailable right now. Nothing was changed; try again once it is back.";
    }
    return error.message;
  }
  return "The write failed. Nothing was changed.";
}

interface CorrectionOutcome {
  before: MemoryItem;
  after: MemoryItem;
  outcome: string | null;
}

interface CorrectVariables {
  before: MemoryItem;
  statement: string;
  reason: string;
  idempotencyKey: string;
}

interface ReverseVariables {
  targetId: number;
  kind: "archive" | "correction";
}

type DetailMode = "view" | "edit" | "preview";

interface MemoryDetailProps {
  /** The summary item clicked in the list. */
  item: MemoryItem;
  /** Scope label the item belongs to (drives every API call). */
  scope: string;
  onClose: () => void;
  /** Open a different item (e.g. the new belief after a correction). */
  onSelect: (item: MemoryItem) => void;
}

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="grid grid-cols-[7.5rem_1fr] gap-2">
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="min-w-0">{children}</dd>
    </div>
  );
}

/**
 * MEM-04 detail drawer: the full `get_fact` record with provenance,
 * validity/transaction clocks, S/P/O decomposition, and related episode
 * IDs only (never episode bodies). Hosts the correction flow (edit →
 * preview → confirm, reason required), archive with confirmation, and
 * reversal of either. All writes show an optimistic pending state, then
 * the server result; failures leave the item untouched and explain why.
 */
export function MemoryDetail({ item, scope, onClose, onSelect }: MemoryDetailProps) {
  const queryClient = useQueryClient();

  const detailQuery = useQuery({
    queryKey: ["memory-detail", scope, item.id],
    queryFn: () => getMemory(scope, item.id),
  });
  const effective: MemoryItem = detailQuery.data ?? item;
  const statement = memoryStatement(effective);
  const archived = isMemoryRetired(effective);

  const [mode, setMode] = useState<DetailMode>("view");
  const [correctedStatement, setCorrectedStatement] = useState("");
  const [reason, setReason] = useState("");
  const [idempotencyKey, setIdempotencyKey] = useState<string | null>(null);
  const [correctionResult, setCorrectionResult] = useState<CorrectionOutcome | null>(null);
  const [showArchiveConfirm, setShowArchiveConfirm] = useState(false);
  const [archiveReason, setArchiveReason] = useState("");
  const [archivedOverride, setArchivedOverride] = useState<boolean | null>(null);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);

  const isArchived = archivedOverride ?? archived;

  const invalidateMemories = () => {
    void queryClient.invalidateQueries({ queryKey: ["memories"] });
    void queryClient.invalidateQueries({ queryKey: ["memory-search"] });
    void queryClient.invalidateQueries({ queryKey: ["memory-detail"] });
  };

  const correctMutation = useMutation({
    mutationFn: (variables: CorrectVariables) =>
      correctMemory({
        scope,
        oldId: variables.before.id,
        statement: variables.statement,
        reason: variables.reason,
        actor: "user",
        idempotencyKey: variables.idempotencyKey,
      }),
    onSuccess: (result: CorrectMemoryResult, variables: CorrectVariables) => {
      setCorrectionResult({
        before: variables.before,
        after: result.item,
        outcome: result.outcome,
      });
      setMode("view");
      setIdempotencyKey(null);
      setStatusMessage(null);
      invalidateMemories();
    },
  });

  const archiveMutation = useMutation({
    mutationFn: () =>
      archiveMemory(scope, effective.id, {
        reason: archiveReason.trim() || undefined,
        actor: "user",
      }),
    onSuccess: () => {
      setArchivedOverride(true);
      setShowArchiveConfirm(false);
      setStatusMessage("Memory archived. It is hidden from current recall and can be restored.");
      invalidateMemories();
    },
  });

  const reverseMutation = useMutation({
    mutationFn: (variables: ReverseVariables) =>
      reverseMemory(scope, variables.targetId, { actor: "user" }),
    onSuccess: (_result, variables) => {
      if (variables.kind === "correction") {
        setCorrectionResult(null);
        setArchivedOverride(variables.targetId === effective.id ? false : null);
        setStatusMessage("Correction reversed — the old belief is current again.");
      } else {
        setArchivedOverride(false);
        setCorrectionResult((current) =>
          current && current.before.id === variables.targetId ? null : current,
        );
        setStatusMessage("Memory restored.");
      }
      invalidateMemories();
    },
  });

  const startCorrect = () => {
    setCorrectedStatement(statement);
    setReason("");
    setIdempotencyKey(null);
    setCorrectionResult(null);
    setStatusMessage(null);
    setMode("edit");
  };

  const previewCorrect = () => {
    setIdempotencyKey((key) => key ?? newIdempotencyKey());
    setMode("preview");
  };

  const confirmCorrect = () => {
    correctMutation.mutate({
      before: effective,
      statement: correctedStatement.trim(),
      reason: reason.trim(),
      idempotencyKey: idempotencyKey ?? newIdempotencyKey(),
    });
  };

  const canPreview = correctedStatement.trim() !== "" && reason.trim() !== "";

  return (
    <aside
      aria-label={`Memory detail ${effective.id}`}
      className="w-full shrink-0 space-y-4 self-start rounded-lg border bg-card p-4 lg:sticky lg:top-6 lg:w-96"
    >
      <div className="flex items-center justify-between gap-2">
        <h2 className="font-semibold">Memory detail</h2>
        <div className="flex items-center gap-2">
          {isArchived ? <Badge variant="destructive">Archived</Badge> : null}
          <Button type="button" size="sm" variant="ghost" onClick={onClose}>
            Close
          </Button>
        </div>
      </div>

      {detailQuery.isError ? (
        <MemoryErrorBanner
          error={detailQuery.error}
          onRetry={() => void detailQuery.refetch()}
        />
      ) : null}
      {detailQuery.isPending && !detailQuery.data ? (
        <p className="text-sm text-muted-foreground">Loading detail…</p>
      ) : null}

      <dl className="space-y-2 text-sm">
        <Field label="Statement">{statement}</Field>
        <Field label="Kind">{effective.kind}</Field>
        <Field label="ID">#{effective.id}</Field>
        <Field label="Score">{effective.score.toFixed(2)}</Field>
        <Field label="Tokens">{effective.tokens}</Field>
      </dl>

      <div className="space-y-2">
        <h3 className="text-sm font-medium">Provenance</h3>
        <dl className="space-y-2 text-sm">
          <Field label="Scope">{effective.scope || scope}</Field>
          <Field label="Why">{effective.why || "—"}</Field>
          {effective.salience != null ? (
            <Field label="Salience">{effective.salience}</Field>
          ) : null}
          {effective.contradicts != null ? (
            <Field label="Contradicts">#{effective.contradicts}</Field>
          ) : null}
          {effective.superseded_by != null ? (
            <Field label="Superseded by">#{effective.superseded_by}</Field>
          ) : null}
          {effective.episode_id != null ? (
            <Field label="Related episode">Episode #{effective.episode_id}</Field>
          ) : null}
        </dl>
      </div>

      {(effective.subject || effective.predicate || effective.object) && (
        <div className="space-y-2">
          <h3 className="text-sm font-medium">Decomposition</h3>
          <dl className="space-y-2 text-sm">
            {effective.subject ? <Field label="Subject">{effective.subject}</Field> : null}
            {effective.predicate ? (
              <Field label="Predicate">{effective.predicate}</Field>
            ) : null}
            {effective.object ? <Field label="Object">{effective.object}</Field> : null}
          </dl>
        </div>
      )}

      <div className="space-y-2">
        <h3 className="text-sm font-medium">Validity</h3>
        <dl className="space-y-2 text-sm">
          <Field label="Valid from">{formatUnixMs(effective.valid_from) ?? "—"}</Field>
          <Field label="Valid to">{formatUnixMs(effective.valid_to) ?? "present"}</Field>
          <Field label="Transaction from">
            {formatUnixMs(effective.tx_from) ?? "—"}
          </Field>
          <Field label="Transaction to">
            {formatUnixMs(effective.tx_to) ?? "Current belief"}
          </Field>
        </dl>
      </div>

      {statusMessage ? (
        <p role="status" className="text-sm text-muted-foreground">
          {statusMessage}
        </p>
      ) : null}

      {/* Correction result (before/after) with the way back. */}
      {correctionResult ? (
        <section data-testid="correction-result" className="space-y-2 rounded-md border p-3">
          <h3 className="text-sm font-semibold">
            Correction applied
            {correctionResult.outcome ? (
              <span className="text-muted-foreground"> ({correctionResult.outcome})</span>
            ) : null}
          </h3>
          <div className="space-y-1 text-sm">
            <p className="font-medium">Before</p>
            <p>{memoryStatement(correctionResult.before)}</p>
          </div>
          <div className="space-y-1 text-sm">
            <p className="font-medium">After</p>
            <p>{memoryStatement(correctionResult.after)}</p>
          </div>
          {reverseMutation.isError && reverseMutation.variables?.kind === "correction" ? (
            <p role="alert" className="text-sm text-destructive">
              {writeErrorMessage(reverseMutation.error)}
            </p>
          ) : null}
          <div className="flex flex-wrap gap-2">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={reverseMutation.isPending}
              onClick={() =>
                reverseMutation.mutate({
                  targetId: correctionResult.before.id,
                  kind: "correction",
                })
              }
            >
              {reverseMutation.isPending && reverseMutation.variables?.kind === "correction"
                ? "Reversing…"
                : "Reverse correction"}
            </Button>
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => onSelect(correctionResult.after)}
            >
              View new belief
            </Button>
          </div>
        </section>
      ) : null}

      {/* Optimistic pending state while a correction is in flight. */}
      {correctMutation.isPending ? (
        <div
          data-testid="correction-pending"
          aria-busy="true"
          className="space-y-2 rounded-md border border-dashed p-3 text-sm"
        >
          <p className="font-medium">Pending correction…</p>
          <p>
            <span className="text-muted-foreground">Before: </span>
            {memoryStatement(correctMutation.variables?.before ?? effective)}
          </p>
          <p>
            <span className="text-muted-foreground">After: </span>
            {correctMutation.variables?.statement}
          </p>
          <p className="text-muted-foreground">Waiting for the server result…</p>
        </div>
      ) : null}
      {correctMutation.isError ? (
        <p role="alert" className="text-sm text-destructive">
          {writeErrorMessage(correctMutation.error)}
        </p>
      ) : null}

      {/* Correction edit → preview → confirm. */}
      {mode === "edit" && !isArchived ? (
        <div className="space-y-3 rounded-md border p-3">
          <div className="space-y-1.5">
            <Label htmlFor="memory-corrected-statement">Corrected statement</Label>
            <Textarea
              id="memory-corrected-statement"
              value={correctedStatement}
              onChange={(event) => setCorrectedStatement(event.target.value)}
              maxLength={2000}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="memory-correction-reason">Reason</Label>
            <Input
              id="memory-correction-reason"
              value={reason}
              onChange={(event) => setReason(event.target.value)}
              maxLength={500}
              placeholder="Why is this changing?"
            />
            {reason.trim() === "" ? (
              <p className="text-xs text-muted-foreground">A reason is required.</p>
            ) : null}
          </div>
          <p className="text-sm text-muted-foreground">
            This will retire the old belief and create a new one.
          </p>
          <div className="flex gap-2">
            <Button type="button" size="sm" disabled={!canPreview} onClick={previewCorrect}>
              Preview correction
            </Button>
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => {
                setMode("view");
                setIdempotencyKey(null);
              }}
            >
              Cancel
            </Button>
          </div>
        </div>
      ) : null}

      {mode === "preview" && !isArchived ? (
        <div className="space-y-3 rounded-md border p-3">
          <h3 className="text-sm font-semibold">Preview correction</h3>
          <p className="text-sm text-muted-foreground">
            This will retire the old belief and create a new one.
          </p>
          <div className="space-y-1 text-sm">
            <p className="font-medium">Before</p>
            <p>{statement}</p>
          </div>
          <div className="space-y-1 text-sm">
            <p className="font-medium">After</p>
            <p>{correctedStatement.trim()}</p>
          </div>
          <p className="text-sm">
            <span className="text-muted-foreground">Reason: </span>
            {reason.trim()}
          </p>
          <div className="flex gap-2">
            <Button
              type="button"
              size="sm"
              disabled={correctMutation.isPending}
              onClick={confirmCorrect}
            >
              {correctMutation.isPending ? "Correcting…" : "Confirm correction"}
            </Button>
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={correctMutation.isPending}
              onClick={() => {
                setMode("edit");
                setIdempotencyKey(null);
              }}
            >
              Back to edit
            </Button>
          </div>
        </div>
      ) : null}

      {/* Optimistic pending state while an archive is in flight. */}
      {archiveMutation.isPending ? (
        <p data-testid="archive-pending" aria-busy="true" className="text-sm">
          Archiving… <span className="text-muted-foreground">Waiting for the server result…</span>
        </p>
      ) : null}
      {archiveMutation.isError ? (
        <p role="alert" className="text-sm text-destructive">
          {writeErrorMessage(archiveMutation.error)}
        </p>
      ) : null}
      {reverseMutation.isError && reverseMutation.variables?.kind === "archive" ? (
        <p role="alert" className="text-sm text-destructive">
          {writeErrorMessage(reverseMutation.error)}
        </p>
      ) : null}

      {/* Archive confirmation, then reversal once archived. */}
      {showArchiveConfirm && !isArchived ? (
        <div className="space-y-3 rounded-md border p-3">
          <p className="text-sm">
            Archive this memory? It will be hidden from current recall.
          </p>
          <div className="space-y-1.5">
            <Label htmlFor="memory-archive-reason">Archive reason (optional)</Label>
            <Input
              id="memory-archive-reason"
              value={archiveReason}
              onChange={(event) => setArchiveReason(event.target.value)}
              maxLength={500}
            />
          </div>
          <p className="text-sm text-muted-foreground">
            Archiving is reversible — you can restore this memory afterwards.
          </p>
          <div className="flex gap-2">
            <Button
              type="button"
              size="sm"
              variant="destructive"
              disabled={archiveMutation.isPending}
              onClick={() => archiveMutation.mutate()}
            >
              Confirm archive
            </Button>
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={archiveMutation.isPending}
              onClick={() => setShowArchiveConfirm(false)}
            >
              Cancel
            </Button>
          </div>
        </div>
      ) : null}

      {mode === "view" ? (
        <div className="flex flex-wrap gap-2">
          {!isArchived ? (
            <>
              <Button type="button" size="sm" onClick={startCorrect}>
                Correct
              </Button>
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => {
                  setArchiveReason("");
                  setShowArchiveConfirm(true);
                }}
              >
                Archive
              </Button>
            </>
          ) : (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={reverseMutation.isPending}
              onClick={() => reverseMutation.mutate({ targetId: effective.id, kind: "archive" })}
            >
              {reverseMutation.isPending && reverseMutation.variables?.kind === "archive"
                ? "Reversing…"
                : "Reverse archive"}
            </Button>
          )}
        </div>
      ) : null}
    </aside>
  );
}
