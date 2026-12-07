import { createBrowserRouter } from "react-router-dom";

import { Layout } from "@/app/layout";
import { ActivityPage } from "@/features/activity/ActivityPage";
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
      { path: "projects", element: <ProjectsPage /> },
    ],
  },
]);