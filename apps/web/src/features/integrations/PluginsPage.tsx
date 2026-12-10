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
import { apiFetch } from "@/lib/api";
import { describeApiError } from "@/lib/errors";

/**
 * Plugin lifecycle management (EXT-04).
 *
 * Plugins are sandboxed WASM components (no filesystem, no
 * network, no native code, no shell). This page discovers and
 * installs bundles from operator-approved local directories,
 * configures them against their declared schema (secret-valued
 * keys are rejected by the server), and enables/disables/
 * uninstalls them.
 *
 * Enabling registers the plugin's tools (risk `medium`) but
 * does **not** assign them to any agent and grants no
 * permissions — every call still needs explicit assignment and
 * the usual permission/approval path. The page renders only
 * allowlisted fields (name/key/version/tools/checksum/status);
 * bundle paths and secrets never appear.
 */

const toolEntrySchema = z.object({
  key: z.string(),
  remote_key: z.string().optional(),
});

const pluginSchema = z.object({
  id: z.string(),
  key: z.string(),
  version: z.string(),
  name: z.string(),
  description: z.string().optional(),
  status: z.string(),
  checksum: z.string().optional(),
  checksum_algorithm: z.string().optional(),
  config: z.record(z.string(), z.unknown()).default({}),
  config_schema: z.record(z.string(), z.unknown()).default({}),
  tools: z.array(toolEntrySchema).default([]),
  row_version: z.number().optional(),
  last_error: z.string().nullable().optional(),
  installed_at: z.string().nullable().optional(),
});
type Plugin = z.infer<typeof pluginSchema>;

const pluginListSchema = z.object({ items: z.array(pluginSchema) });

const capabilitiesSchema = z.object({
  tools: z.array(toolEntrySchema).default([]),
  permissions: z.record(z.string(), z.unknown()).default({}),
});

function listPlugins(): Promise<{ items: Plugin[] }> {
  return apiFetch("/plugins", pluginListSchema);
}

function discoverPlugin(sourceDir: string): Promise<Plugin> {
  return apiFetch("/plugins/discover", pluginSchema, {
    method: "POST",
    body: JSON.stringify({ source_dir: sourceDir }),
  });
}

function installPlugin(sourceDir: string, checksum?: string): Promise<Plugin> {
  return apiFetch("/plugins/install", pluginSchema, {
    method: "POST",
    body: JSON.stringify({
      source_dir: sourceDir,
      ...(checksum ? { checksum } : {}),
    }),
  });
}

function pluginAction(id: string, action: string): Promise<Plugin> {
  return apiFetch(`/plugins/${id}/${action}`, pluginSchema, { method: "POST" });
}

function configurePlugin(
  id: string,
  config: Record<string, unknown>,
  expectedVersion?: number,
): Promise<Plugin> {
  return apiFetch(`/plugins/${id}/configure`, pluginSchema, {
    method: "POST",
    body: JSON.stringify({
      config,
      ...(expectedVersion !== undefined ? { expected_version: expectedVersion } : {}),
    }),
  });
}

function fetchCapabilities(id: string) {
  return apiFetch(`/plugins/${id}/capabilities`, capabilitiesSchema);
}

function errorMessage(error: unknown, fallback: string): string {
  return describeApiError(error, fallback).message;
}

function statusVariant(
  status: string,
): "secondary" | "destructive" | "outline" | "default" {
  if (status === "enabled") return "secondary";
  if (status === "uninstalled") return "destructive";
  return "outline";
}

function abbrevChecksum(checksum?: string): string {
  if (!checksum) return "—";
  return checksum.length > 14 ? `${checksum.slice(0, 12)}…` : checksum;
}

export function PluginsPage() {
  const queryClient = useQueryClient();
  const [sourceDir, setSourceDir] = useState("");
  const [checksum, setChecksum] = useState("");
  const [configDrafts, setConfigDrafts] = useState<Record<string, string>>({});
  const [openConfigFor, setOpenConfigFor] = useState<string | null>(null);
  const [capabilitiesFor, setCapabilitiesFor] = useState<string | null>(null);

  const plugins = useQuery({ queryKey: ["plugins"], queryFn: listPlugins });
  const capabilities = useQuery({
    queryKey: ["plugin-capabilities", capabilitiesFor],
    queryFn: () => fetchCapabilities(capabilitiesFor as string),
    enabled: capabilitiesFor !== null,
  });

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ["plugins"] });
    void queryClient.invalidateQueries({ queryKey: ["plugin-capabilities"] });
  };

  const actionMutation = (action: string, fallback: string) => ({
    mutationFn: (id: string) => pluginAction(id, action),
    onSuccess: () => {
      toast.success("Done");
      invalidate();
    },
    onError: (error: unknown) => toast.error(errorMessage(error, fallback)),
  });
  const enableMutation = useMutation(actionMutation("enable", "Failed to enable plugin"));
  const disableMutation = useMutation(actionMutation("disable", "Failed to disable plugin"));
  const uninstallMutation = useMutation(
    actionMutation("uninstall", "Failed to uninstall plugin"),
  );

  const discoverMutation = useMutation({
    mutationFn: () => discoverPlugin(sourceDir.trim()),
    onSuccess: () => {
      toast.success("Plugin discovered");
      invalidate();
    },
    onError: (error) => toast.error(errorMessage(error, "Discovery failed")),
  });
  const installMutation = useMutation({
    mutationFn: () => installPlugin(sourceDir.trim(), checksum.trim() || undefined),
    onSuccess: () => {
      toast.success("Plugin installed");
      invalidate();
    },
    onError: (error) => toast.error(errorMessage(error, "Install failed")),
  });
  const configureMutation = useMutation({
    mutationFn: (plugin: Plugin) => {
      const raw = configDrafts[plugin.id] ?? JSON.stringify(plugin.config ?? {});
      let parsed: unknown;
      try {
        parsed = JSON.parse(raw);
      } catch {
        throw new Error("Config must be valid JSON");
      }
      if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
        throw new Error("Config must be a JSON object");
      }
      return configurePlugin(
        plugin.id,
        parsed as Record<string, unknown>,
        plugin.row_version,
      );
    },
    onSuccess: () => {
      toast.success("Plugin configured");
      setOpenConfigFor(null);
      invalidate();
    },
    onError: (error) => toast.error(errorMessage(error, "Configure failed")),
  });

  const busy =
    discoverMutation.isPending ||
    installMutation.isPending ||
    enableMutation.isPending ||
    disableMutation.isPending ||
    uninstallMutation.isPending ||
    configureMutation.isPending;

  return (
    <div className="mx-auto max-w-4xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Plugins</h1>
        <p className="text-sm text-muted-foreground">
          Sandboxed WASM plugins — no filesystem, no network, no native code, no
          shell. Enabling a plugin registers its tools (risk medium) but does not
          assign them to any agent and grants no permissions; tools still need
          explicit agent assignment and approval.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Discover / install from a local bundle</CardTitle>
          <CardDescription>
            The bundle directory must sit under an approved install root and
            contain manifest.json, plugin.wasm, and checksum.sha256 (or pass the
            expected SHA-256 explicitly). Nothing is downloaded.
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-3">
          <div className="space-y-1">
            <Label htmlFor="plugin-source-dir">Bundle directory</Label>
            <Input
              id="plugin-source-dir"
              aria-label="Bundle directory"
              placeholder="C:\\path\\to\\bundle"
              value={sourceDir}
              onChange={(event) => setSourceDir(event.target.value)}
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor="plugin-checksum">Expected SHA-256 (optional)</Label>
            <Input
              id="plugin-checksum"
              aria-label="Expected SHA-256"
              placeholder="64 hex characters"
              value={checksum}
              onChange={(event) => setChecksum(event.target.value)}
            />
          </div>
          <div className="flex gap-2">
            <Button
              type="button"
              variant="outline"
              disabled={busy || !sourceDir.trim()}
              onClick={() => discoverMutation.mutate()}
            >
              Discover
            </Button>
            <Button
              type="button"
              disabled={busy || !sourceDir.trim()}
              onClick={() => installMutation.mutate()}
            >
              Install
            </Button>
          </div>
        </CardContent>
      </Card>

      {plugins.isPending ? <p>Loading plugins…</p> : null}
      {plugins.isError ? (
        <p className="text-sm text-destructive">
          {errorMessage(plugins.error, "Failed to load plugins")}
        </p>
      ) : null}
      {plugins.data && plugins.data.items.length === 0 ? (
        <p className="text-sm text-muted-foreground">No plugins discovered yet.</p>
      ) : null}

      {plugins.data?.items.map((plugin) => (
        <Card key={plugin.id}>
          <CardHeader>
            <div className="flex items-center justify-between gap-2">
              <CardTitle>{plugin.name}</CardTitle>
              <Badge variant={statusVariant(plugin.status)}>{plugin.status}</Badge>
            </div>
            <CardDescription>
              {plugin.key}@{plugin.version} · sha256 {abbrevChecksum(plugin.checksum)}{" "}
              · filesystem: none · network: none
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            {plugin.description ? (
              <p className="text-sm text-muted-foreground">{plugin.description}</p>
            ) : null}
            {plugin.tools.length > 0 ? (
              <ul className="space-y-1 text-sm">
                {plugin.tools.map((tool) => (
                  <li key={tool.key}>
                    <code>{tool.key}</code>
                    {tool.remote_key ? (
                      <span className="text-muted-foreground"> ({tool.remote_key})</span>
                    ) : null}
                  </li>
                ))}
              </ul>
            ) : null}
            {plugin.last_error ? (
              <p className="text-sm text-destructive">
                Last error: {plugin.last_error.slice(0, 200)}
              </p>
            ) : null}

            <div className="flex flex-wrap gap-2">
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() =>
                  setCapabilitiesFor(capabilitiesFor === plugin.id ? null : plugin.id)
                }
              >
                Capabilities
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={
                  busy ||
                  !(plugin.status === "installed" || plugin.status === "configured")
                }
                onClick={() => {
                  setOpenConfigFor(openConfigFor === plugin.id ? null : plugin.id);
                  setConfigDrafts((drafts) => ({
                    ...drafts,
                    [plugin.id]: drafts[plugin.id] ?? JSON.stringify(plugin.config ?? {}, null, 2),
                  }));
                }}
              >
                Configure
              </Button>
              <Button
                type="button"
                size="sm"
                disabled={
                  busy ||
                  !(
                    plugin.status === "installed" ||
                    plugin.status === "configured" ||
                    plugin.status === "disabled" ||
                    plugin.status === "enabled"
                  )
                }
                onClick={() => enableMutation.mutate(plugin.id)}
              >
                Enable
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busy || plugin.status !== "enabled"}
                onClick={() => disableMutation.mutate(plugin.id)}
              >
                Disable
              </Button>
              <Button
                type="button"
                variant="destructive"
                size="sm"
                disabled={busy || plugin.status === "uninstalled"}
                onClick={() => uninstallMutation.mutate(plugin.id)}
              >
                Uninstall
              </Button>
            </div>

            {openConfigFor === plugin.id ? (
              <div className="space-y-2">
                <Label htmlFor={`plugin-config-${plugin.id}`}>Plugin config (JSON)</Label>
                <Textarea
                  id={`plugin-config-${plugin.id}`}
                  aria-label="Plugin config"
                  rows={5}
                  value={configDrafts[plugin.id] ?? ""}
                  onChange={(event) =>
                    setConfigDrafts((drafts) => ({
                      ...drafts,
                      [plugin.id]: event.target.value,
                    }))
                  }
                />
                <p className="text-xs text-muted-foreground">
                  Validated against the plugin&apos;s config schema. Secret-valued keys
                  are rejected — plugin config never stores secrets.
                </p>
                <Button
                  type="button"
                  size="sm"
                  disabled={busy}
                  onClick={() => configureMutation.mutate(plugin)}
                >
                  Save config
                </Button>
              </div>
            ) : null}

            {capabilitiesFor === plugin.id ? (
              capabilities.isPending ? (
                <p className="text-sm text-muted-foreground">Loading capabilities…</p>
              ) : capabilities.data ? (
                <div className="space-y-1 text-sm">
                  <p className="text-muted-foreground">
                    permissions: filesystem none · network none
                  </p>
                  <ul className="space-y-1">
                    {capabilities.data.tools.map((tool) => (
                      <li key={tool.key}>
                        <code>{tool.key}</code>
                      </li>
                    ))}
                  </ul>
                </div>
              ) : capabilities.isError ? (
                <p className="text-sm text-destructive">
                  {errorMessage(capabilities.error, "Failed to load capabilities")}
                </p>
              ) : null
            ) : null}
          </CardContent>
        </Card>
      ))}
    </div>
  );
}
