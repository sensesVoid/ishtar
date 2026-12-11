import { Activity, Archive, Bot, Brain, CalendarClock, FolderKanban, History, KeyRound, LayoutDashboard, MessageSquare, Moon, PlayCircle, Plug, Puzzle, Sun, Workflow } from "lucide-react";
import { useQuery } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { NavLink, Outlet } from "react-router-dom";

import { useEventStreamContext } from "@/app/event-stream";
import { listApprovals, pollInterval, useExecutionLiveInvalidation } from "@/features/executions/api";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { apiFetch } from "@/lib/api";
import { healthSchema } from "@/lib/schemas";
import { cn } from "@/lib/utils";

const NAV = [
  { to: "/", label: "Overview", icon: LayoutDashboard, end: true },
  { to: "/activity", label: "Activity", icon: Activity, end: false },
  { to: "/chat", label: "Chat", icon: MessageSquare, end: false },
  { to: "/projects", label: "Projects", icon: FolderKanban, end: false },
  { to: "/memory", label: "Memory", icon: Brain, end: false },
  { to: "/agents", label: "Agents", icon: Bot, end: false },
  { to: "/executions", label: "Executions", icon: PlayCircle, end: false },
  { to: "/history", label: "History", icon: History, end: false },
  { to: "/schedules", label: "Schedules", icon: CalendarClock, end: false },
  { to: "/workflows", label: "Workflows", icon: Workflow, end: false },
  { to: "/artifacts", label: "Artifacts", icon: Archive, end: false },
  { to: "/integrations/mcp", label: "MCP servers", icon: Plug, end: false },
  { to: "/integrations/plugins", label: "Plugins", icon: Puzzle, end: false },
  { to: "/settings/connections", label: "Connections", icon: KeyRound, end: false },
];

const STREAM_LABEL: Record<string, string> = {
  connecting: "Connecting…",
  open: "Live",
  closed: "Reconnecting…",
};

const THEME_KEY = "ishtar-theme";

function persistedDarkMode(): boolean {
  try {
    return window.localStorage.getItem(THEME_KEY) === "dark";
  } catch {
    return false;
  }
}

/** Application shell: sidebar navigation plus a status header. */
export function Layout() {
  const { status } = useEventStreamContext();
  const [darkMode, setDarkMode] = useState(persistedDarkMode);

  useEffect(() => {
    document.documentElement.classList.toggle("dark", darkMode);
    try {
      window.localStorage.setItem(THEME_KEY, darkMode ? "dark" : "light");
    } catch {
      // Theme preference is optional when storage is unavailable.
    }
  }, [darkMode]);
  const health = useQuery({
    queryKey: ["health"],
    queryFn: () => apiFetch("/health", healthSchema),
    refetchInterval: 15_000,
  });
  useExecutionLiveInvalidation();
  const pendingApprovals = useQuery({
    queryKey: ["pending-approvals"],
    queryFn: () => listApprovals({ status: "pending" }),
    refetchInterval: pollInterval(status),
  });
  const pendingCount = pendingApprovals.data?.items.length ?? 0;

  const apiState = health.isPending
    ? "checking"
    : health.isError
      ? "down"
      : "up";

  return (
    <div className="flex min-h-screen">
      <aside className="flex w-56 flex-col border-r bg-muted/30">
        <div className="flex h-14 items-center gap-2 border-b px-4 text-lg font-semibold">
          <img src="/Ishtar.png" alt="" className="h-8 w-8 shrink-0 object-contain" />
          <span>ISHTAR</span>
        </div>
        <nav className="flex flex-1 flex-col gap-1 p-2">
          {NAV.map(({ to, label, icon: Icon, end }) => (
            <NavLink
              key={to}
              to={to}
              end={end}
              className={({ isActive }) =>
                cn(
                  "flex items-center gap-2 rounded-md px-3 py-2 text-sm font-medium transition-colors",
                  isActive
                    ? "bg-accent text-accent-foreground"
                    : "text-muted-foreground hover:bg-accent/60 hover:text-foreground",
                )
              }
            >
              <Icon className="h-4 w-4" />
              {label}
              {label === "Executions" && pendingCount > 0 ? (
                <Badge
                  variant="destructive"
                  className="ml-auto"
                  data-testid="pending-approvals-count"
                >
                  {pendingCount}
                </Badge>
              ) : null}
            </NavLink>
          ))}
        </nav>
      </aside>

      <div className="flex min-w-0 flex-1 flex-col">
        <header className="flex h-14 items-center justify-end gap-3 border-b px-6">
          <Button
            type="button"
            variant="ghost"
            size="icon"
            aria-label={darkMode ? "Switch to light mode" : "Switch to dark mode"}
            aria-pressed={darkMode}
            title={darkMode ? "Switch to light mode" : "Switch to dark mode"}
            onClick={() => setDarkMode((current) => !current)}
          >
            {darkMode ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
          </Button>
          <span className="text-sm text-muted-foreground">API</span>
          <Badge
            variant={apiState === "up" ? "secondary" : "destructive"}
            data-testid="api-status"
          >
            {apiState}
          </Badge>
          <span className="text-sm text-muted-foreground">Stream</span>
          <Badge
            variant={status === "open" ? "secondary" : "outline"}
            data-testid="stream-status"
          >
            {STREAM_LABEL[status] ?? status}
          </Badge>
        </header>

        <main className="flex-1 overflow-auto p-6">
          <Outlet />
        </main>
      </div>
    </div>
  );
}