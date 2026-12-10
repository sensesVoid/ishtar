import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { z } from "zod";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { apiFetch, apiFetchEmpty } from "@/lib/api";
import { describeApiError } from "@/lib/errors";

/**
 * Connections + encrypted credentials (EXT-05).
 *
 * Secrets are encrypted at rest (ChaCha20-Poly1305) and are
 * never shown after saving: the API returns `secret_configured`
 * only, and this page renders allowlisted fields (provider,
 * name, scrubbed config, status, health). The secret inputs are
 * write-only password fields — always empty on render, cleared
 * after submit. Rotating a secret means saving a new value from
 * Edit; blank keeps the stored secret, and the remove-secret
 * checkbox deletes it server-side.
 */

// Mirror of the server-side redaction (ishtar-security
// `redact_value`): secret-shaped config keys are dropped before
// display or edit-draft prefill so a hostile/compromised payload
// can never render secret_ref/ciphertext/nonce/master-key
// values. There is no user `secret_ref` config field — the only
// secret indicator is the top-level `secret_configured` flag.
const EXTRA_REDACTED_KEYS = new Set([
  "ciphertext",
  "nonce",
  "master_key",
  "ishtar_master_key",
]);
const SECRET_KEY_EXACT = new Set([
  "_execution_token",
  "execution_token",
  "password",
  "passwd",
  "pwd",
  "secret",
  "api_key",
  "apikey",
  "authorization",
  "auth_token",
  "access_token",
  "refresh_token",
  "id_token",
  "client_secret",
  "private_key",
  "connection_string",
  "database_url",
  "db_url",
  "credential",
  "credentials",
  "bearer",
  "bearer_token",
  "token",
]);
const SECRET_KEY_MARKERS = [
  "password",
  "passwd",
  "api_key",
  "apikey",
  "secret",
  "credential",
  "authorization",
  "private_key",
  "access_token",
  "refresh_token",
  "client_secret",
  "connection_string",
  "database_url",
  "execution_token",
  "bearer_token",
];

function isRedactedConfigKey(key: string): boolean {
  const lower = key.trim().toLowerCase();
  if (!lower) return false;
  if (EXTRA_REDACTED_KEYS.has(lower)) return true;
  if (
    lower === "secret_ref" ||
    lower === "secret_refs" ||
    lower.endsWith("_secret_ref") ||
    lower.endsWith("_secret_refs")
  ) {
    return true;
  }
  if (SECRET_KEY_EXACT.has(lower) || lower.endsWith("_token")) return true;
  return SECRET_KEY_MARKERS.some((marker) => lower.includes(marker));
}

function scrubConfigValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(scrubConfigValue);
  if (value !== null && typeof value === "object") {
    return Object.fromEntries(
      Object.entries(value as Record<string, unknown>)
        .filter(([key]) => !isRedactedConfigKey(key))
        .map(([key, entry]) => [key, scrubConfigValue(entry)]),
    );
  }
  return value;
}

const connectionSchema = z.object({
  id: z.string(),
  provider: z.string(),
  name: z.string(),
  config: z
    .record(z.string(), z.unknown())
    .default({})
    .transform(
      (config) =>
        scrubConfigValue(config) as Record<string, unknown>,
    ),
  secret_configured: z.boolean().default(false),
  status: z.string(),
  health: z.record(z.string(), z.unknown()).default({}),
  created_at: z.string().optional(),
  updated_at: z.string().optional(),
});
type Connection = z.infer<typeof connectionSchema>;

const connectionListSchema = z.object({ items: z.array(connectionSchema) });
type ConnectionList = z.infer<typeof connectionListSchema>;

function listConnections(): Promise<ConnectionList> {
  return apiFetch("/connections", connectionListSchema);
}

function createConnection(body: Record<string, unknown>): Promise<Connection> {
  return apiFetch("/connections", connectionSchema, {
    method: "POST",
    body: JSON.stringify(body),
  });
}

function updateConnection(
  id: string,
  body: Record<string, unknown>,
): Promise<Connection> {
  return apiFetch(`/connections/${id}`, connectionSchema, {
    method: "PUT",
    body: JSON.stringify(body),
  });
}

function testConnection(id: string): Promise<Connection> {
  return apiFetch(`/connections/${id}/test`, connectionSchema, { method: "POST" });
}

function removeConnection(id: string): Promise<void> {
  return apiFetchEmpty(`/connections/${id}`, { method: "DELETE" });
}

function errorMessage(error: unknown, fallback: string): string {
  return describeApiError(error, fallback).message;
}

function parseConfig(raw: string): Record<string, unknown> {
  if (!raw.trim()) return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    throw new Error("Config must be valid JSON");
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new Error("Config must be a JSON object");
  }
  return parsed as Record<string, unknown>;
}

function statusVariant(
  status: string,
): "secondary" | "destructive" | "outline" | "default" {
  if (status === "connected") return "secondary";
  if (status === "failed" || status === "needs_auth") return "destructive";
  return "outline";
}

function healthLine(conn: Connection): string | null {
  const { checked_at: checkedAt, ok, status_code: statusCode, error } = conn.health;
  if (typeof checkedAt !== "string" && typeof ok !== "boolean") return null;
  const when = typeof checkedAt === "string" ? ` · checked ${checkedAt}` : "";
  if (ok === true && typeof statusCode === "number") {
    return `Health: ok (${statusCode})${when}`;
  }
  if (ok === false) {
    const detail = typeof error === "string" && error ? ` (${error})` : "";
    const code = typeof statusCode === "number" ? ` (${statusCode})` : "";
    return `Health: failed${detail || code}${when}`;
  }
  return null;
}

interface EditDraft {
  provider: string;
  name: string;
  config: string;
  secret: string;
  clearSecret: boolean;
}

export function ConnectionsPage() {
  const queryClient = useQueryClient();
  const [provider, setProvider] = useState("");
  const [name, setName] = useState("");
  const [configText, setConfigText] = useState("{}");
  const [secret, setSecret] = useState("");
  const [editing, setEditing] = useState<Connection | null>(null);
  const [draft, setDraft] = useState<EditDraft>({
    provider: "",
    name: "",
    config: "{}",
    secret: "",
    clearSecret: false,
  });

  const connections = useQuery({
    queryKey: ["connections"],
    queryFn: listConnections,
  });

  const upsertCache = (updated: Connection) => {
    queryClient.setQueryData<ConnectionList>(["connections"], (current) => {
      if (!current) return { items: [updated] };
      const exists = current.items.some((item) => item.id === updated.id);
      return {
        items: exists
          ? current.items.map((item) => (item.id === updated.id ? updated : item))
          : [...current.items, updated],
      };
    });
  };

  const createMutation = useMutation({
    mutationFn: () => {
      const body: Record<string, unknown> = {
        provider: provider.trim(),
        name: name.trim(),
        config: parseConfig(configText),
      };
      if (secret) body.secret = secret;
      return createConnection(body);
    },
    onSuccess: (created) => {
      toast.success("Connection added");
      upsertCache(created);
      setProvider("");
      setName("");
      setConfigText("{}");
      setSecret("");
    },
    onError: (error) => toast.error(errorMessage(error, "Failed to add connection")),
  });

  const updateMutation = useMutation({
    mutationFn: (conn: Connection) => {
      const body: Record<string, unknown> = {
        provider: draft.provider.trim(),
        name: draft.name.trim(),
        config: parseConfig(draft.config),
      };
      if (draft.secret) {
        body.secret = draft.secret;
      } else if (draft.clearSecret) {
        body.clear_secret = true;
      }
      return updateConnection(conn.id, body);
    },
    onSuccess: (updated) => {
      toast.success("Connection saved");
      upsertCache(updated);
      setEditing(null);
      setDraft({ provider: "", name: "", config: "{}", secret: "", clearSecret: false });
    },
    onError: (error) => toast.error(errorMessage(error, "Failed to save connection")),
  });

  const testMutation = useMutation({
    mutationFn: (conn: Connection) => testConnection(conn.id),
    onSuccess: (updated) => {
      upsertCache(updated);
    },
    onError: (error) => toast.error(errorMessage(error, "Connection test failed")),
  });

  const removeMutation = useMutation({
    mutationFn: (conn: Connection) => removeConnection(conn.id),
    onSuccess: (_data, conn) => {
      toast.success("Connection removed");
      queryClient.setQueryData<ConnectionList>(["connections"], (current) =>
        current
          ? { items: current.items.filter((item) => item.id !== conn.id) }
          : current,
      );
      if (editing?.id === conn.id) setEditing(null);
    },
    onError: (error) => toast.error(errorMessage(error, "Failed to remove connection")),
  });

  const busy =
    createMutation.isPending ||
    updateMutation.isPending ||
    testMutation.isPending ||
    removeMutation.isPending;

  const openEdit = (conn: Connection) => {
    setEditing(conn);
    setDraft({
      provider: conn.provider,
      name: conn.name,
      config: JSON.stringify(conn.config ?? {}, null, 2),
      secret: "",
      clearSecret: false,
    });
  };

  return (
    <div className="mx-auto max-w-4xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Connections</h1>
        <p className="text-sm text-muted-foreground">
          External services with encrypted credentials. Secrets are encrypted
          at rest and never shown after saving — this page only displays
          whether one is configured, plus the last health check. Saving a
          new secret from Edit rotates it; the old value is never displayed.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Add connection</CardTitle>
          <CardDescription>
            Provider examples: http, opencode, mcp, github. Config is a JSON
            object (for http, include the url); secret keys inside config are
            stripped by the server — pass the secret in the secret field.
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-3">
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1">
              <Label htmlFor="connection-provider">Provider</Label>
              <Input
                id="connection-provider"
                aria-label="Provider"
                placeholder="http"
                value={provider}
                onChange={(event) => setProvider(event.target.value)}
              />
            </div>
            <div className="space-y-1">
              <Label htmlFor="connection-name">Name</Label>
              <Input
                id="connection-name"
                aria-label="Name"
                placeholder="my-service"
                value={name}
                onChange={(event) => setName(event.target.value)}
              />
            </div>
          </div>
          <div className="space-y-1">
            <Label htmlFor="connection-config">Config (JSON)</Label>
            <Textarea
              id="connection-config"
              aria-label="Config (JSON)"
              rows={3}
              value={configText}
              onChange={(event) => setConfigText(event.target.value)}
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor="connection-secret">Secret (optional)</Label>
            <Input
              id="connection-secret"
              aria-label="Secret (optional)"
              type="password"
              autoComplete="off"
              placeholder="Stored encrypted; never shown again"
              value={secret}
              onChange={(event) => setSecret(event.target.value)}
            />
          </div>
          <Button
            type="button"
            disabled={busy || !provider.trim() || !name.trim()}
            onClick={() => createMutation.mutate()}
          >
            Add connection
          </Button>
        </CardContent>
      </Card>

      {connections.isPending ? <p>Loading connections…</p> : null}
      {connections.isError ? (
        <p className="text-sm text-destructive">
          {errorMessage(connections.error, "Failed to load connections")}
        </p>
      ) : null}
      {connections.data && connections.data.items.length === 0 ? (
        <p className="text-sm text-muted-foreground">No connections yet.</p>
      ) : null}

      {connections.data?.items.map((conn) => {
        const health = healthLine(conn);
        const isEditing = editing?.id === conn.id;
        return (
          <Card key={conn.id}>
            <CardHeader>
              <div className="flex items-center justify-between gap-2">
                <CardTitle>{conn.name}</CardTitle>
                <Badge variant={statusVariant(conn.status)}>{conn.status}</Badge>
              </div>
              <CardDescription>
                {conn.provider} ·{" "}
                {conn.secret_configured ? "Secret configured" : "No secret configured"}
                {conn.updated_at ? ` · updated ${conn.updated_at}` : ""}
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-3">
              {health ? (
                <p className="text-sm text-muted-foreground">{health}</p>
              ) : (
                <p className="text-sm text-muted-foreground">
                  No health check recorded yet.
                </p>
              )}
              <div className="flex flex-wrap gap-2">
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => testMutation.mutate(conn)}
                >
                  Test
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy}
                  onClick={() => (isEditing ? setEditing(null) : openEdit(conn))}
                >
                  Edit
                </Button>
                <Button
                  type="button"
                  variant="destructive"
                  disabled={busy}
                  onClick={() => removeMutation.mutate(conn)}
                >
                  Remove
                </Button>
              </div>

              {isEditing ? (
                <div className="space-y-3 border-t pt-3">
                  <div className="grid gap-3 sm:grid-cols-2">
                    <div className="space-y-1">
                      <Label htmlFor="edit-provider">Provider</Label>
                      <Input
                        id="edit-provider"
                        aria-label="Edit provider"
                        value={draft.provider}
                        onChange={(event) =>
                          setDraft({ ...draft, provider: event.target.value })
                        }
                      />
                    </div>
                    <div className="space-y-1">
                      <Label htmlFor="edit-name">Name</Label>
                      <Input
                        id="edit-name"
                        aria-label="Edit name"
                        value={draft.name}
                        onChange={(event) =>
                          setDraft({ ...draft, name: event.target.value })
                        }
                      />
                    </div>
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="edit-config">Config (JSON)</Label>
                    <Textarea
                      id="edit-config"
                      aria-label="Edit config (JSON)"
                      rows={3}
                      value={draft.config}
                      onChange={(event) =>
                        setDraft({ ...draft, config: event.target.value })
                      }
                    />
                  </div>
                  <div className="space-y-1">
                    <Label htmlFor="edit-secret">New secret (rotate)</Label>
                    <Input
                      id="edit-secret"
                      aria-label="New secret (rotate)"
                      type="password"
                      autoComplete="off"
                      placeholder="Leave blank to keep the stored secret"
                      value={draft.secret}
                      onChange={(event) =>
                        setDraft({ ...draft, secret: event.target.value })
                      }
                    />
                    <p className="text-xs text-muted-foreground">
                      Saving a new secret rotates it (re-encrypted); the
                      previous value is never displayed.
                    </p>
                  </div>
                  <label className="flex items-center gap-2 text-sm">
                    <input
                      type="checkbox"
                      checked={draft.clearSecret}
                      onChange={(event) =>
                        setDraft({ ...draft, clearSecret: event.target.checked })
                      }
                    />
                    Remove stored secret
                  </label>
                  <div className="flex gap-2">
                    <Button
                      type="button"
                      disabled={busy || !draft.provider.trim() || !draft.name.trim()}
                      onClick={() => updateMutation.mutate(conn)}
                    >
                      Save connection
                    </Button>
                    <Button
                      type="button"
                      variant="outline"
                      disabled={busy}
                      onClick={() => setEditing(null)}
                    >
                      Cancel
                    </Button>
                  </div>
                </div>
              ) : null}
            </CardContent>
          </Card>
        );
      })}
    </div>
  );
}
