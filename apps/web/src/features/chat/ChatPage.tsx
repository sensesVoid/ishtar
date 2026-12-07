import { useEffect, useMemo, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams } from "react-router-dom";
import { toast } from "sonner";

import { useEventStreamContext } from "@/app/event-stream";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ApiError } from "@/lib/api";

import { listProjects } from "@/features/projects/api";
import { uploadArtifact } from "@/features/artifacts/api";
import { getSession, listModelCatalogue, listSessions } from "@/features/chat/api";
import { Composer } from "@/features/chat/Composer";
import { ModelPicker } from "@/features/chat/ModelPicker";
import { SessionList } from "@/features/chat/SessionList";
import { Transcript } from "@/features/chat/Transcript";
import { useChatStream } from "@/features/chat/use-chat-stream";
import type { ChatMessage, ModelRef } from "@/features/chat/types";

/** The `project_context` record SessionService stores in session metadata (COR-05). */
interface ProjectContextMeta {
  status?: string;
  project_id?: string | null;
  project_name?: string;
  error?: string;
}

/** Read the project-context record out of a session's free-form metadata. */
function projectContextMeta(metadata: unknown): ProjectContextMeta | null {
  if (metadata == null || typeof metadata !== "object" || Array.isArray(metadata)) {
    return null;
  }
  const record = (metadata as Record<string, unknown>).project_context;
  if (record == null || typeof record !== "object" || Array.isArray(record)) {
    return null;
  }
  return record as ProjectContextMeta;
}

/** Error text worth showing inline; ApiError carries the server message. */
function errorMessage(error: unknown, fallback: string): string {
  if (error instanceof ApiError) {
    return error.message;
  }
  return error instanceof Error ? error.message : fallback;
}

/**
 * Chat workspace (COR-04): three regions — session history on the left,
 * the live transcript and composer in the centre, and an inspector on
 * the right (model for the next message, project, token usage
 * placeholder). Streaming arrives over the shared event stream.
 */
export function ChatPage() {
  const { sessionId } = useParams<{ sessionId: string }>();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const { status: streamStatus } = useEventStreamContext();

  const [selectedModel, setSelectedModel] = useState<ModelRef | null>(null);
  const [sendError, setSendError] = useState<string | null>(null);
  const [lastFailedSend, setLastFailedSend] = useState<{
    text: string;
    model?: ModelRef;
  } | null>(null);

  const sessions = useQuery({ queryKey: ["sessions"], queryFn: listSessions });
  const sessionDetail = useQuery({
    queryKey: ["session", sessionId ?? ""],
    queryFn: () => getSession(sessionId as string),
    enabled: sessionId != null,
  });
  const catalogue = useQuery({
    queryKey: ["model-catalogue"],
    queryFn: listModelCatalogue,
    staleTime: 60_000,
  });
  const projects = useQuery({ queryKey: ["projects"], queryFn: listProjects });

  const chat = useChatStream(sessionId);

  const sessionList = sessions.data?.items ?? [];
  const session =
    sessionDetail.data ??
    sessionList.find((item) => item.id === sessionId) ??
    null;

  // The picker defaults to the session's configured model; switching it
  // changes the model sent with the next prompt (per-message override).
  useEffect(() => {
    if (session && session.model_provider && session.model_id) {
      setSelectedModel({
        provider_id: session.model_provider,
        model_id: session.model_id,
      });
    } else {
      setSelectedModel(null);
    }
    // Only re-default when the selected session changes.
  }, [sessionId]);

  const project = useMemo(
    () => projects.data?.items.find((item) => item.id === session?.project_id) ?? null,
    [projects.data, session?.project_id],
  );

  // The inspector resolves the project name from the active list; for an
  // archived project (absent from that list) fall back to the name recorded
  // in the session metadata when the context was pushed (COR-05).
  const contextMeta = projectContextMeta(session?.metadata);
  const contextNotApplied =
    session?.project_id != null && contextMeta?.status === "failed";
  const projectName =
    project?.name ??
    (session?.project_id != null && contextMeta?.project_id === session.project_id
      ? contextMeta.project_name
      : undefined) ??
    "No project";

  const sessionUsable =
    session?.status === "active" && Boolean(session.opencode_session_id);

  async function handleSend(text: string) {
    const model = selectedModel ?? undefined;
    setSendError(null);
    try {
      await chat.send(text, model);
      setLastFailedSend(null);
    } catch (error) {
      // Provider/gateway failures (e.g. 502) surface inline above the
      // composer with a retry that re-sends the same text (COR-04; the
      // stable error-code mapping lands in COR-07).
      setSendError(errorMessage(error, "Could not send the message."));
      setLastFailedSend({ text, model });
    }
  }

  async function handleRetrySend() {
    if (!lastFailedSend) {
      return;
    }
    await handleSend(lastFailedSend.text);
  }

  async function handleRetryMessage(message: ChatMessage) {
    try {
      await chat.retry(message);
    } catch (error) {
      toast.error(errorMessage(error, "Could not retry this turn."));
    }
  }

  async function handleStop() {
    try {
      await chat.stop();
    } catch (error) {
      toast.error(errorMessage(error, "Could not stop the response."));
    }
  }

  // The composer's paperclip saves the file as an artifact in the session's
  // project (unfiled when the session has none) — Phase 1 does not attach
  // files to the prompt itself (COR-06).
  async function handleAttach(file: File) {
    try {
      const artifact = await uploadArtifact(file, session?.project_id);
      toast.success(`Saved artifact “${artifact.name}”`);
      void queryClient.invalidateQueries({
        queryKey: ["project-artifacts", session?.project_id ?? ""],
      });
      void queryClient.invalidateQueries({ queryKey: ["artifacts"] });
    } catch (error) {
      toast.error(errorMessage(error, "Could not upload the file."));
    }
  }

  const providers = catalogue.data?.providers ?? [];
  const models = catalogue.data?.items ?? [];

  return (
    <div
      className="-m-6 grid h-[calc(100dvh-3.5rem)] grid-cols-1 lg:grid-cols-[16rem_minmax(0,1fr)_18rem]"
      data-testid="chat-workspace"
    >
      {/* Left: session history */}
      <aside className="flex min-h-0 flex-col border-r bg-muted/30" aria-label="Session history">
        <SessionList
          sessions={sessionList}
          loading={sessions.isPending}
          error={sessions.isError}
          selectedId={sessionId ?? null}
          onSelect={(id) => navigate(`/chat/${id}`)}
          providers={providers}
          models={models}
          catalogueError={catalogue.isError}
          onCreated={(id) => {
            queryClient.invalidateQueries({ queryKey: ["session", id] });
            navigate(`/chat/${id}`);
          }}
        />
      </aside>

      {/* Centre: transcript + composer */}
      <section className="flex min-h-0 min-w-0 flex-col" aria-label="Conversation">
        <header className="flex flex-wrap items-center gap-2 border-b px-4 py-3">
          <h1 className="truncate text-base font-semibold">
            {session ? session.title : "Chat"}
          </h1>
          {session ? (
            <Badge
              variant={session.status === "failed" ? "destructive" : "secondary"}
            >
              {session.status}
            </Badge>
          ) : null}
          {session?.last_error ? (
            <span className="text-xs text-destructive">{session.last_error}</span>
          ) : null}
        </header>

        {streamStatus !== "open" ? (
          <p
            className="border-b bg-muted/50 px-4 py-2 text-xs text-muted-foreground"
            role="status"
            data-testid="stream-disconnected"
          >
            {streamStatus === "connecting"
              ? "Live updates connecting…"
              : "Live updates disconnected — reconnecting. Messages still save; refresh if streaming stalls."}
          </p>
        ) : null}

        <div className="min-h-0 flex-1 overflow-y-auto">
          <Transcript
            messages={chat.messages}
            loading={chat.isLoading}
            error={chat.isError}
            hasSession={sessionId != null}
            onRetry={(message) => void handleRetryMessage(message)}
            retryPending={chat.isRetrying}
            onRefetch={() =>
              queryClient.invalidateQueries({ queryKey: ["chat-messages", sessionId ?? ""] })
            }
          />
        </div>

        {sendError ? (
          <div
            className="mx-4 mb-2 flex items-center gap-3 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm"
            role="alert"
            data-testid="prompt-error"
          >
            <p className="min-w-0 flex-1 text-destructive">
              {sendError} The gateway did not accept this message.
            </p>
            {lastFailedSend ? (
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={chat.isSending}
                onClick={() => void handleRetrySend()}
                aria-label="Retry send"
              >
                Retry
              </Button>
            ) : null}
          </div>
        ) : null}

        <div className="border-t px-4 py-3">
          <Composer
            streaming={chat.streaming}
            disabled={sessionId == null || (session != null && !sessionUsable)}
            sendPending={chat.isSending}
            stopPending={chat.isStopping}
            onSend={handleSend}
            onStop={handleStop}
            onAttachFile={sessionId != null ? handleAttach : undefined}
          />
        </div>
      </section>

      {/* Right: inspector */}
      <aside className="hidden min-h-0 overflow-y-auto border-l p-4 lg:block" aria-label="Inspector">
        <div className="space-y-4">
          <div>
            <h2 className="pb-1.5 text-sm font-semibold">Model</h2>
            {catalogue.isError ? (
              <div role="alert" className="space-y-2">
                <p className="text-sm text-destructive">
                  Model catalogue unavailable from the gateway.
                </p>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => void catalogue.refetch()}
                >
                  Retry loading models
                </Button>
              </div>
            ) : (
              <ModelPicker
                providers={providers}
                models={models}
                value={selectedModel}
                onChange={setSelectedModel}
                disabled={sessionId == null}
                label="Next message model"
              />
            )}
            <p className="pt-1.5 text-xs text-muted-foreground">
              Applies to the next message in this session.
            </p>
          </div>

          <div>
            <h2 className="pb-1 text-sm font-semibold">Project</h2>
            <p className="text-sm text-muted-foreground">{projectName}</p>
            {contextNotApplied ? (
              <p
                className="pt-1 text-sm text-destructive"
                role="status"
                data-testid="project-context-warning"
              >
                project context not applied.
              </p>
            ) : null}
          </div>

          <div>
            <h2 className="pb-1 text-sm font-semibold">Session</h2>
            <dl className="space-y-1 text-sm text-muted-foreground">
              <div className="flex justify-between gap-2">
                <dt>Status</dt>
                <dd>{session?.status ?? "—"}</dd>
              </div>
              <div className="flex justify-between gap-2">
                <dt>Session model</dt>
                <dd className="truncate">
                  {session?.model_id ?? "gateway default"}
                </dd>
              </div>
              <div className="flex justify-between gap-2">
                <dt>Last message</dt>
                <dd>{session?.last_message_at ?? "—"}</dd>
              </div>
            </dl>
          </div>

          <div>
            <h2 className="pb-1 text-sm font-semibold">Token usage</h2>
            <p className="text-sm text-muted-foreground">
              Not reported by the gateway yet — usage will appear here once
              streaming exposes it.
            </p>
          </div>
        </div>
      </aside>
    </div>
  );
}
