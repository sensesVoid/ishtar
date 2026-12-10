import { createBrowserRouter } from "react-router-dom";

import { Layout } from "@/app/layout";
import { ActivityPage } from "@/features/activity/ActivityPage";
import { ArtifactsPage } from "@/features/artifacts/ArtifactsPage";
import { AgentDetailPage } from "@/features/agents/AgentDetailPage";
import { AgentListPage } from "@/features/agents/AgentListPage";
import { ChatPage } from "@/features/chat/ChatPage";
import { ExecutionPage } from "@/features/executions/ExecutionPage";
import { HistoryPage } from "@/features/executions/HistoryPage";
import { McpPage } from "@/features/integrations/McpPage";
import { PluginsPage } from "@/features/integrations/PluginsPage";
import { MemoryPage } from "@/features/memory/MemoryPage";
import { ConnectionsPage } from "@/features/settings/ConnectionsPage";
import { SchedulesPage } from "@/features/schedules/SchedulesPage";
import { WorkflowRunPage } from "@/features/workflows/WorkflowRunPage";
import { WorkflowsPage } from "@/features/workflows/WorkflowsPage";
import { ProjectDetailPage } from "@/features/projects/ProjectDetailPage";
import { ProjectsPage } from "@/features/projects/ProjectsPage";

function OverviewPage() {
  return (
    <div className="mx-auto max-w-3xl space-y-2">
      <h1 className="text-2xl font-semibold">Overview</h1>
      <p className="text-sm text-muted-foreground">
        ISHTAR is your local agent workspace. Use the sidebar to browse
        projects and watch live activity.
      </p>
    </div>
  );
}

export const router = createBrowserRouter([
  {
    path: "/",
    element: <Layout />,
    children: [
      { index: true, element: <OverviewPage /> },
      { path: "activity", element: <ActivityPage /> },
      { path: "chat", element: <ChatPage /> },
      { path: "chat/:sessionId", element: <ChatPage /> },
      { path: "projects", element: <ProjectsPage /> },
      { path: "projects/:projectId", element: <ProjectDetailPage /> },
      { path: "memory", element: <MemoryPage /> },
      { path: "agents", element: <AgentListPage /> },
      { path: "agents/:agentId", element: <AgentDetailPage /> },
      { path: "executions", element: <ExecutionPage /> },
      { path: "executions/:taskId", element: <ExecutionPage /> },
      { path: "history", element: <HistoryPage /> },
      { path: "schedules", element: <SchedulesPage /> },
      { path: "workflows", element: <WorkflowsPage /> },
      { path: "workflows/:workflowId/runs/:runId", element: <WorkflowRunPage /> },
      { path: "artifacts", element: <ArtifactsPage /> },
      { path: "integrations/mcp", element: <McpPage /> },
      { path: "integrations/plugins", element: <PluginsPage /> },
      { path: "settings/connections", element: <ConnectionsPage /> },
    ],
  },
]);