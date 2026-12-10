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
import { listAgents } from "@/features/agents/api";
import { apiFetch } from "@/lib/api";
import { describeApiError } from "@/lib/errors";

/**
 * External MCP server management (EXT-03).
 *
 * ISHTAR is the MCP client: external servers are configured here,
 * never inside OpenCode. Their tools are discovered into the
 * registry (risk `medium`, no automatic agent assignment) and every
 * call still passes the gateway's assignment + permission +
 * approval + budget path.
 *
 * Secret discipline: this page never renders secret values or even
 * secret-reference names returned by the API (`has_secret_ref`
 * presence only). The form collects reference *names* ephemerally
 * and sends `{ secret_ref: "<name>" }` objects — values live only
 * in the server's `ISHTAR_MCP_SECRET_*` environment. Labelled
 * fields below are stable hooks for the component tests.
 */

const selectClass =
  "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

const serverSchema = z.object({
  id: z.string(),
  name: z.string(),
  transport: z.string(),
  config: z.record(z.string(), z.unknown()).default({}),
  status: z.string(),
  capabilities: z.record(z.string(), z.unknown()).default({}),
  last_error: z.string().nullable().optional(),
  version: z.number().optional(),
  created_at: z.string().optional(),
  updated_at: z.string().optional(),
});
type McpServer = z.infer<typeof serverSchema>;

const serverListSchema = z.object({ items: z.array(serverSchema) });

const testResultSchema = z.object({
  ok: z.boolean(),
  error_code: z.string().nullable().optional(),
  error: z.string().nullable().optional(),
  tool_count: z.number(),
  tools: z.array(z.string()).default([]),
});
type McpTestResult = z.infer<typeof testResultSchema>;

const assignResultSchema = z.object({
  agent_id: z.string(),
  tool_id: z.string(),
  tool_key: z.string(),
  enabled: z.boolean(),
});

const deleteResultSchema = z.object({
  id: z.string(),
  deleted: z.boolean(),
});

function listServers(): Promise<{ items: McpServer[] }> {
  return apiFetch("/mcp/servers", serverListSchema);
}

function createServer(input: {
  name: string;
  transport: string;
  config: Record<string, unknown>;
}): Promise<McpServer> {
  return apiFetch("/mcp/servers", serverSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

function updateServer(
  id: string,
  input: {
    name: string;
    transport: string;
    config: Record<string, unknown>;
    expected_version?: number;
  },
): Promise<McpServer> {
  return apiFetch(`/mcp/servers/${id}`, serverSchema, {
    method: "PUT",
    body: JSON.stringify(input),
  });
}

function deleteServer(id: string): Promise<{ id: string; deleted: boolean }> {
  return apiFetch(`/mcp/servers/${id}`, deleteResultSchema, { method: "DELETE" });
}

function serverAction(id: string, action: string): Promise<McpServer> {
  return apiFetch(`/mcp/servers/${id}/${action}`, serverSchema, { method: "POST" });
}

function testServer(id: string): Promise<McpTestResult> {
  return apiFetch(`/mcp/servers/${id}/test`, testResultSchema, { method: "POST" });
}

function assignTool(
  serverId: string,
  agentId: string,
  toolKey: string,
): Promise<z.infer<typeof assignResultSchema>> {
  return apiFetch(`/mcp/servers/${serverId}/assign`, assignResultSchema, {
    method: "POST",
    body: JSON.stringify({ agent_id: agentId, tool_key: toolKey }),
  });
}

function errorMessage(error: unknown, fallback: string): string {
  return describeApiError(error, fallback).message;
}

function statusVariant(
  status: string,
): "secondary" | "destructive" | "outline" | "default" {
  if (status === "connected") return "secondary";
  if (status === "failed" || status === "needs_auth") return "destructive";
  return "outline";
}

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function asArray(value: unknown): Array<Record<string, unknown>> {
  if (!Array.isArray(value)) return [];
  return value
    .filter((item): item is Record<string, unknown> => asRecord(item) === item)
    .map((item) => item as Record<string, unknown>);
}

function asString(value: unknown): string {
  return typeof value === "string" ? value : "";
}

interface CapabilityTool {
  key: string;
  label: string;
  description: string;
}

function capabilityTools(server: McpServer): CapabilityTool[] {
  return asArray(server.capabilities.tools).flatMap((tool) => {
    const key = asString(tool.key);
    if (!key) return [];
    const remote = asString(tool.remote_name) || asString(tool.title) || key;
    return [{ key, label: remote, description: asString(tool.description).slice(0, 200) }];
  });
}

interface SecretRefRow {
  key: string;
  reference: string;
}

/** Public config (`has_secret_ref` only) → editable form rows. The
 * reference *name* is never present client-side, so rows start
 * blank and must be re-entered to keep an entry on edit. */
function secretRowsFromConfig(
  config: Record<string, unknown>,
  field: "env" | "headers",
): SecretRefRow[] {
  const entries = asRecord(config[field]);
  const rows = Object.keys(entries).map((key) => ({ key, reference: "" }));
  return rows.length > 0 ? rows : [{ key: "", reference: "" }];
}

function buildSecretRefMap(
  rows: SecretRefRow[],
  label: string,
): { ok: true; map: Record<string, { secret_ref: string }> } | { ok: false; error: string } {
  const out: Record<string, { secret_ref: string }> = {};
  for (const row of rows) {
    const key = row.key.trim();
    const reference = row.reference.trim();
    if (!key && !reference) continue;
    if (!key || !reference) {
      return {
        ok: false,
        error: `${label}: enter both a name and a secret reference name (values are never typed or stored here).`,
      };
    }
    out[key] = { secret_ref: reference };
  }
  return { ok: true, map: out };
}

interface ServerFormValues {
  name: string;
  transport: "stdio" | "http";
  command: string;
  argsText: string;
  envRows: SecretRefRow[];
  workingDir: string;
  url: string;
  headerRows: SecretRefRow[];
  authReference: string;
}

function emptyForm(): ServerFormValues {
  return {
    name: "",
    transport: "stdio",
    command: "",
    argsText: "",
    envRows: [{ key: "", reference: "" }],
    workingDir: "",
    url: "",
    headerRows: [{ key: "", reference: "" }],
    authReference: "",
  };
}

function formFromServer(server: McpServer): ServerFormValues {
  const config = server.config;
  const args = Array.isArray(config.args)
    ? config.args.filter((a): a is string => typeof a === "string")
    : [];
  return {
    name: server.name,
    transport: server.transport === "http" ? "http" : "stdio",
    command: asString(config.command),
    argsText: args.join("\n"),
    envRows: secretRowsFromConfig(config, "env"),
    workingDir: asString(config.working_dir),
    url: asString(config.url),
    headerRows: secretRowsFromConfig(config, "headers"),
    authReference: "",
  };
}

type BuildConfigResult =
  | { ok: true; config: Record<string, unknown> }
  | { ok: false; error: string };

function buildConfig(values: ServerFormValues): BuildConfigResult {
  if (values.transport === "stdio") {
    const env = buildSecretRefMap(values.envRows, "Environment");
    if (!env.ok) return { ok: false, error: env.error };
    const config: Record<string, unknown> = {
      command: values.command.trim(),
      args: values.argsText
        .split("\n")
        .map((line) => line.trim())
        .filter((line) => line.length > 0),
    };
    if (Object.keys(env.map).length > 0) config.env = env.map;
    const workingDir = values.workingDir.trim();
    if (workingDir) config.working_dir = workingDir;
    return { ok: true, config };
  }
  const headers = buildSecretRefMap(values.headerRows, "Header");
  if (!headers.ok) return { ok: false, error: headers.error };
  const config: Record<string, unknown> = { url: values.url.trim() };
  if (Object.keys(headers.map).length > 0) config.headers = headers.map;
  const authReference = values.authReference.trim();
  if (authReference) config.secret_ref = authReference;
  return { ok: true, config };
}

function SecretRefRows({
  idPrefix,
  rows,
  keyLabel,
  onChange,
}: {
  idPrefix: string;
  rows: SecretRefRow[];
  keyLabel: string;
  onChange: (rows: SecretRefRow[]) => void;
}) {
  const update = (index: number, patch: Partial<SecretRefRow>) => {
    onChange(rows.map((row, i) => (i === index ? { ...row, ...patch } : row)));
  };
  return (
    <div className="space-y-2">
      {rows.map((row, index) => (
        <div key={index} className="grid grid-cols-2 gap-2">
          <div className="space-y-1.5">
            <Label htmlFor={`${idPrefix}-key-${index}`}>{keyLabel}</Label>
            <Input
              id={`${idPrefix}-key-${index}`}
              value={row.key}
              onChange={(event) => update(index, { key: event.target.value })}
              placeholder={keyLabel === "Environment key" ? "MY_SECRET" : "X-Api-Key"}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor={`${idPrefix}-ref-${index}`}>Secret reference name</Label>
            <Input
              id={`${idPrefix}-ref-${index}`}
              value={row.reference}
              onChange={(event) => update(index, { reference: event.target.value })}
              placeholder="MY_REF (name only — never a secret value)"
              autoComplete="off"
            />
          </div>
        </div>
      ))}
      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={() => onChange([...rows, { key: "", reference: "" }])}
      >
        Add another reference
      </Button>
    </div>
  );
}

function ServerForm({
  initial,
  submitLabel,
  pending,
  onSubmit,
}: {
  initial: ServerFormValues;
  submitLabel: string;
  pending: boolean;
  onSubmit: (values: ServerFormValues) => Promise<void>;
}) {
  const [values, setValues] = useState<ServerFormValues>(initial);
  const [formError, setFormError] = useState<string | null>(null);

  const set = <K extends keyof ServerFormValues>(key: K, value: ServerFormValues[K]) =>
    setValues((current) => ({ ...current, [key]: value }));

  const handleSubmit = async (event: React.FormEvent) => {
    event.preventDefault();
    const config = buildConfig(values);
    if (!config.ok) {
      setFormError(config.error);
      return;
    }
    setFormError(null);
    await onSubmit(values);
  };

  return (
    <form onSubmit={handleSubmit} className="space-y-4">
      <div className="grid grid-cols-2 gap-4">
        <div className="space-y-1.5">
          <Label htmlFor="mcp-name">Server name</Label>
          <Input
            id="mcp-name"
            value={values.name}
            onChange={(event) => set("name", event.target.value)}
            required
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="mcp-transport">Transport</Label>
          <select
            id="mcp-transport"
            className={selectClass}
            value={values.transport}
            onChange={(event) => set("transport", event.target.value as "stdio" | "http")}
          >
            <option value="stdio">stdio (local process)</option>
            <option value="http">http (remote server)</option>
          </select>
        </div>
      </div>

      {values.transport === "stdio" ? (
        <>
          <div className="space-y-1.5">
            <Label htmlFor="mcp-command">
              Command (MCP server executable, run directly — no shell)
            </Label>
            <Input
              id="mcp-command"
              value={values.command}
              onChange={(event) => set("command", event.target.value)}
              placeholder="node"
              required
            />
            <p className="text-xs text-muted-foreground">
              The executable is spawned directly with no shell. Shell interpreters are
              rejected by the server.
            </p>
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="mcp-args">Arguments (one per line)</Label>
            <Textarea
              id="mcp-args"
              value={values.argsText}
              onChange={(event) => set("argsText", event.target.value)}
              placeholder={"server.js\n--port 9"}
            />
          </div>
          <SecretRefRows
            idPrefix="mcp-env"
            rows={values.envRows}
            keyLabel="Environment key"
            onChange={(rows) => set("envRows", rows)}
          />
          <div className="space-y-1.5">
            <Label htmlFor="mcp-working-dir">
              Working directory (optional, restricted workspace)
            </Label>
            <Input
              id="mcp-working-dir"
              value={values.workingDir}
              onChange={(event) => set("workingDir", event.target.value)}
              placeholder="Defaults to the ISHTAR_DATA_DIR/mcp workspace"
            />
          </div>
        </>
      ) : (
        <>
          <div className="space-y-1.5">
            <Label htmlFor="mcp-url">Server URL</Label>
            <Input
              id="mcp-url"
              value={values.url}
              onChange={(event) => set("url", event.target.value)}
              placeholder="https://mcp.example.com/mcp"
              required
            />
            <p className="text-xs text-muted-foreground">
              Public http(s) URLs only — loopback, private, and metadata addresses are
              blocked (SSRF policy).
            </p>
          </div>
          <SecretRefRows
            idPrefix="mcp-headers"
            rows={values.headerRows}
            keyLabel="Header name"
            onChange={(rows) => set("headerRows", rows)}
          />
          <div className="space-y-1.5">
            <Label htmlFor="mcp-auth-ref">Authorization secret reference</Label>
            <Input
              id="mcp-auth-ref"
              value={values.authReference}
              onChange={(event) => set("authReference", event.target.value)}
              placeholder="Reference name for the bearer token (optional)"
              autoComplete="off"
            />
          </div>
        </>
      )}

      <p className="text-xs text-muted-foreground">
        Secret values are never entered or stored here. Only reference names are sent;
        the values live in the server&apos;s ISHTAR_MCP_SECRET_* environment.
      </p>
      {formError ? (
        <p className="text-sm text-destructive" role="alert">
          {formError}
        </p>
      ) : null}
      <Button type="submit" disabled={pending}>
        {submitLabel}
      </Button>
    </form>
  );
}

function CapabilitiesPanel({ server }: { server: McpServer }) {
  const tools = capabilityTools(server);
  const resources = asArray(server.capabilities.resources);
  const prompts = asArray(server.capabilities.prompts);
  const agentsQuery = useQuery({ queryKey: ["agents-for-mcp"], queryFn: () => listAgents() });
  const agents = agentsQuery.data?.items ?? [];
  const queryClient = useQueryClient();
  const [agentId, setAgentId] = useState("");
  const [toolKey, setToolKey] = useState("");

  const assign = useMutation({
    mutationFn: () => assignTool(server.id, agentId, toolKey),
    onSuccess: () => {
      toast.success(`Assigned ${toolKey} to the selected agent`);
      void queryClient.invalidateQueries({ queryKey: ["mcp-servers"] });
    },
    onError: (error: unknown) =>
      toast.error(errorMessage(error, "Assignment failed.")),
  });

  return (
    <div className="space-y-4 border-t pt-4">
      <div>
        <h3 className="text-sm font-medium">Tools</h3>
        {tools.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No tools discovered yet — connect, then run discovery.
          </p>
        ) : (
          <ul className="space-y-1 text-sm">
            {tools.map((tool) => (
              <li key={tool.key}>
                <span className="font-mono">{tool.key}</span>{" "}
                <span className="text-muted-foreground">
                  {tool.label} — risk medium
                  {tool.description ? ` · ${tool.description}` : ""}
                </span>
              </li>
            ))}
          </ul>
        )}
      </div>
      <div>
        <h3 className="text-sm font-medium">Resources</h3>
        {resources.length === 0 ? (
          <p className="text-sm text-muted-foreground">None advertised.</p>
        ) : (
          <ul className="space-y-1 text-sm">
            {resources.map((resource, index) => (
              <li key={index}>
                <span className="font-mono">{asString(resource.uri)}</span>{" "}
                <span className="text-muted-foreground">
                  {asString(resource.name)}
                  {asString(resource.mime_type) ? ` · ${asString(resource.mime_type)}` : ""}
                </span>
              </li>
            ))}
          </ul>
        )}
      </div>
      <div>
        <h3 className="text-sm font-medium">Prompts</h3>
        {prompts.length === 0 ? (
          <p className="text-sm text-muted-foreground">None advertised.</p>
        ) : (
          <ul className="space-y-1 text-sm">
            {prompts.map((prompt, index) => (
              <li key={index}>
                <span className="font-medium">{asString(prompt.name)}</span>{" "}
                <span className="text-muted-foreground">
                  {asString(prompt.description).slice(0, 200)}
                </span>
              </li>
            ))}
          </ul>
        )}
      </div>

      <div className="space-y-2 border-t pt-4">
        <h3 className="text-sm font-medium">Assign a tool to an agent</h3>
        <p className="text-xs text-muted-foreground">
          Assignment only — the agent still needs explicit permission policy to call
          the tool. Nothing is assigned automatically.
        </p>
        <div className="grid grid-cols-2 gap-2">
          <div className="space-y-1.5">
            <Label htmlFor={`assign-agent-${server.id}`}>Assign to agent</Label>
            <select
              id={`assign-agent-${server.id}`}
              className={selectClass}
              value={agentId}
              onChange={(event) => setAgentId(event.target.value)}
            >
              <option value="">Select an agent</option>
              {agents.map((agent) => (
                <option key={agent.id} value={agent.id}>
                  {agent.name}
                </option>
              ))}
            </select>
          </div>
          <div className="space-y-1.5">
            <Label htmlFor={`assign-tool-${server.id}`}>Tool to assign</Label>
            <select
              id={`assign-tool-${server.id}`}
              className={selectClass}
              value={toolKey}
              onChange={(event) => setToolKey(event.target.value)}
            >
              <option value="">Select a discovered tool</option>
              {tools.map((tool) => (
                <option key={tool.key} value={tool.key}>
                  {tool.key}
                </option>
              ))}
            </select>
          </div>
        </div>
        <Button
          type="button"
          size="sm"
          disabled={!agentId || !toolKey || assign.isPending}
          onClick={() => assign.mutate()}
        >
          Assign tool
        </Button>
      </div>
    </div>
  );
}

export function McpPage() {
  const queryClient = useQueryClient();
  const [showCreate, setShowCreate] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [capabilitiesFor, setCapabilitiesFor] = useState<string | null>(null);
  const [testResults, setTestResults] = useState<Record<string, string>>({});

  const serversQuery = useQuery({ queryKey: ["mcp-servers"], queryFn: listServers });
  const servers = serversQuery.data?.items ?? [];

  const invalidate = () =>
    void queryClient.invalidateQueries({ queryKey: ["mcp-servers"] });

  const create = useMutation({
    mutationFn: (values: ServerFormValues) => {
      const config = buildConfig(values);
      if (!config.ok) throw new Error(config.error);
      return createServer({
        name: values.name.trim(),
        transport: values.transport,
        config: config.config,
      });
    },
    onSuccess: (server) => {
      toast.success(`Added MCP server “${server.name}”`);
      setShowCreate(false);
      invalidate();
    },
    onError: (error: unknown) => toast.error(errorMessage(error, "Failed to add server.")),
  });

  const update = useMutation({
    mutationFn: ({ server, values }: { server: McpServer; values: ServerFormValues }) => {
      const config = buildConfig(values);
      if (!config.ok) throw new Error(config.error);
      return updateServer(server.id, {
        name: values.name.trim(),
        transport: values.transport,
        config: config.config,
        expected_version: server.version,
      });
    },
    onSuccess: (server) => {
      toast.success(`Updated “${server.name}”`);
      setEditingId(null);
      invalidate();
    },
    onError: (error: unknown) => toast.error(errorMessage(error, "Failed to update server.")),
  });

  const remove = useMutation({
    mutationFn: (id: string) => deleteServer(id),
    onSuccess: () => {
      toast.success("MCP server removed");
      invalidate();
    },
    onError: (error: unknown) => toast.error(errorMessage(error, "Failed to remove server.")),
  });

  const action = useMutation({
    mutationFn: ({ id, name }: { id: string; name: string }) => serverAction(id, name),
    onSuccess: (_data, variables) => {
      toast.success(`Server ${variables.name} succeeded`);
      invalidate();
    },
    onError: (error: unknown) => toast.error(errorMessage(error, "Server action failed.")),
  });

  const runTest = async (server: McpServer) => {
    try {
      const result = await testServer(server.id);
      const text = result.ok
        ? `${result.tool_count} tools advertised: ${result.tools.join(", ") || "none"}`
        : `Test failed (${result.error_code ?? "error"}): ${result.error ?? "unknown error"}`;
      setTestResults((current) => ({ ...current, [server.id]: text }));
      if (result.ok) {
        toast.success(`“${server.name}” responded`);
      } else {
        toast.error(text);
      }
    } catch (error) {
      const text = errorMessage(error, "Test failed.");
      setTestResults((current) => ({ ...current, [server.id]: text }));
      toast.error(text);
    }
  };

  return (
    <div className="mx-auto max-w-5xl space-y-6">
      <div className="flex items-start justify-between gap-4">
        <div>
          <h1 className="text-2xl font-semibold">External MCP servers</h1>
          <p className="text-sm text-muted-foreground">
            ISHTAR connects to external MCP servers as a client. Discovered tools are
            proxied through the ISHTAR gateway — assignment and permission are still
            required per call.
          </p>
        </div>
        <Button type="button" onClick={() => setShowCreate((value) => !value)}>
          Add server
        </Button>
      </div>

      {showCreate ? (
        <Card>
          <CardHeader>
            <CardTitle>New MCP server</CardTitle>
            <CardDescription>
              Stdio servers run directly (no shell) in a restricted workspace. HTTP
              servers must be public URLs; headers and auth use secret references only.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <ServerForm
              initial={emptyForm()}
              submitLabel="Create server"
              pending={create.isPending}
              onSubmit={async (values) => {
                await create.mutateAsync(values);
              }}
            />
          </CardContent>
        </Card>
      ) : null}

      {serversQuery.isPending ? (
        <p className="text-sm text-muted-foreground">Loading MCP servers…</p>
      ) : serversQuery.isError ? (
        <div className="space-y-2">
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(serversQuery.error, "Could not load MCP servers.")}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void serversQuery.refetch()}
          >
            Retry
          </Button>
        </div>
      ) : servers.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          No external MCP servers configured yet.
        </p>
      ) : (
        servers.map((server) => (
          <Card key={server.id}>
            <CardHeader>
              <div className="flex flex-wrap items-center gap-2">
                <CardTitle>{server.name}</CardTitle>
                <Badge variant="outline">{server.transport}</Badge>
                <Badge variant={statusVariant(server.status)}>{server.status}</Badge>
                {server.version != null ? (
                  <span className="text-xs text-muted-foreground">v{server.version}</span>
                ) : null}
              </div>
              <CardDescription>
                Health is checked every 60 seconds while enabled. Disabled servers are
                never probed or connected.
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              {server.last_error ? (
                <p className="text-sm text-destructive" role="alert">
                  {server.last_error.slice(0, 300)}
                </p>
              ) : null}
              {testResults[server.id] ? (
                <p className="text-sm" role="status">
                  {testResults[server.id]}
                </p>
              ) : null}

              <div className="flex flex-wrap gap-2">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => void runTest(server)}
                >
                  Test
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={action.isPending}
                  onClick={() => action.mutate({ id: server.id, name: "connect" })}
                >
                  Connect
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={action.isPending}
                  onClick={() => action.mutate({ id: server.id, name: "disconnect" })}
                >
                  Disconnect
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={action.isPending}
                  onClick={() => action.mutate({ id: server.id, name: "enable" })}
                >
                  Enable
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={action.isPending}
                  onClick={() => action.mutate({ id: server.id, name: "disable" })}
                >
                  Disable
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={action.isPending}
                  onClick={() => action.mutate({ id: server.id, name: "discover" })}
                >
                  Discover
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  aria-expanded={capabilitiesFor === server.id}
                  onClick={() =>
                    setCapabilitiesFor(capabilitiesFor === server.id ? null : server.id)
                  }
                >
                  Capabilities
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => setEditingId(editingId === server.id ? null : server.id)}
                >
                  Edit
                </Button>
                <Button
                  type="button"
                  variant="destructive"
                  size="sm"
                  disabled={remove.isPending}
                  onClick={() => {
                    if (window.confirm(`Remove MCP server “${server.name}”?`)) {
                      remove.mutate(server.id);
                    }
                  }}
                >
                  Delete
                </Button>
              </div>

              {editingId === server.id ? (
                <ServerForm
                  initial={formFromServer(server)}
                  submitLabel="Save changes"
                  pending={update.isPending}
                  onSubmit={async (values) => {
                    await update.mutateAsync({ server, values });
                  }}
                />
              ) : null}

              {capabilitiesFor === server.id ? <CapabilitiesPanel server={server} /> : null}
            </CardContent>
          </Card>
        ))
      )}
    </div>
  );
}
