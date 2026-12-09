import { describe, expect, it, vi } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { ScheduleForm } from "@/features/schedules/ScheduleForm";
import { ScheduleRuns } from "@/features/schedules/ScheduleRuns";
import { SchedulesPage } from "@/features/schedules/SchedulesPage";
import { describeCron, validateCron } from "@/features/schedules/types";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000a2";
const SCHEDULE_ID = "0192f0c0-0000-7000-8000-0000000000b1";
const RUN_ID = "0192f0c0-0000-7000-8000-0000000000c1";
const TASK_ID = "0192f0c0-0000-7000-8000-0000000000d1";
const NEXT_RUN = "2026-12-10T09:00:00Z";

function makeSchedule(overrides: Record<string, unknown> = {}) {
  return {
    id: SCHEDULE_ID,
    project_id: PROJECT_ID,
    name: "Daily report",
    cron: "0 9 * * *",
    timezone: "Europe/London",
    starts_at: null,
    ends_at: null,
    agent_id: AGENT_ID,
    objective: "Produce the daily report",
    success_criteria: {},
    budget: {},
    enabled: true,
    next_run_at: NEXT_RUN,
    last_run_at: "2026-12-09T09:00:00Z",
    last_status: "succeeded",
    misfire_policy: "skip",
    retry_policy: { max_attempts: 3, backoff_secs: 60 },
    created_at: "2026-12-01T08:00:00Z",
    updated_at: "2026-12-01T08:00:00Z",
    ...overrides,
  };
}

function makeRun(overrides: Record<string, unknown> = {}) {
  return {
    id: RUN_ID,
    job_id: SCHEDULE_ID,
    task_id: TASK_ID,
    scheduled_for: "2026-12-09T09:00:00Z",
    status: "succeeded",
    attempt: 1,
    next_attempt_at: null,
    started_at: "2026-12-09T09:00:05Z",
    ended_at: "2026-12-09T09:01:05Z",
    error: null,
    ...overrides,
  };
}

function mockAgentsProjects() {
  server.use(
    http.get("/api/v1/agents", () =>
      HttpResponse.json({
        items: [
          { id: AGENT_ID, name: "Reporter", model_provider: null, model_id: null },
        ],
        next_cursor: null,
      }),
    ),
    http.get("/api/v1/projects", () =>
      HttpResponse.json({
        items: [
          {
            id: PROJECT_ID,
            name: "Atlas",
            description: null,
            instructions: "",
            status: "active",
            created_at: "2026-12-01T08:00:00Z",
            updated_at: "2026-12-01T08:00:00Z",
            archived_at: null,
          },
        ],
      }),
    ),
  );
}

describe("cron helpers", () => {
  it("describes presets human-readably (backend DOW: 1=Sunday, Monday=2)", () => {
    expect(describeCron("* * * * *")).toBe("Every minute");
    expect(describeCron("*/15 * * * *")).toBe("Every 15 minutes");
    expect(describeCron("0 * * * *")).toBe("Hourly at minute 0");
    expect(describeCron("0 9 * * *")).toBe("Daily at 09:00");
    expect(describeCron("0 9 * * 2")).toBe("Weekly on Monday at 09:00");
    expect(describeCron("0 9 * * 1")).toBe("Weekly on Sunday at 09:00");
    expect(describeCron("not a cron")).toBeNull();
  });

  it("validates fields and ranges like the server", () => {
    expect(validateCron("0 9 * * *")).toBeNull();
    expect(validateCron("0 9 * * 2")).toBeNull();
    expect(validateCron("not a cron")).toMatch(/5 or 6 fields/);
    expect(validateCron("61 * * * *")).toMatch(/minute/);
    expect(validateCron("0 25 * * *")).toMatch(/hour/);
    expect(validateCron("* * * *")).toMatch(/5 or 6 fields/);
  });
});

describe("SchedulesPage", () => {
  it("lists schedules with human cron, next run (UTC tooltip), and toggle updates the row", async () => {
    const user = userEvent.setup();
    let enabled = true;
    mockAgentsProjects();
    server.use(
      http.get("/api/v1/schedules", () =>
        HttpResponse.json({
          items: [makeSchedule({ enabled })],
          next_cursor: null,
        }),
      ),
      http.put(`/api/v1/schedules/${SCHEDULE_ID}`, async ({ request }) => {
        const body = (await request.json()) as { enabled?: boolean };
        enabled = body.enabled ?? enabled;
        return HttpResponse.json(makeSchedule({ enabled }));
      }),
    );

    renderWithProviders(<SchedulesPage />);

    expect(await screen.findByText("Daily report")).toBeVisible();
    expect(screen.getByText("Reporter")).toBeVisible();
    expect(screen.getByText("Daily at 09:00")).toBeVisible();
    expect(screen.getByText("Europe/London")).toBeVisible();
    // Next run renders local time with the UTC instant as tooltip.
    const nextRun = screen.getByTitle(/UTC .*2026-12-10T09:00:00/);
    expect(nextRun).toBeVisible();

    await user.click(screen.getByRole("button", { name: /disable schedule/i }));
    await waitFor(() => expect(screen.getByText("Disabled")).toBeVisible());
    expect(enabled).toBe(false);
  });

  it("run now creates a run and leaves next_run_at unchanged", async () => {
    const user = userEvent.setup();
    mockAgentsProjects();
    let runPosts = 0;
    server.use(
      http.get("/api/v1/schedules", () =>
        HttpResponse.json({ items: [makeSchedule()], next_cursor: null }),
      ),
      http.post(`/api/v1/schedules/${SCHEDULE_ID}/run`, () => {
        runPosts += 1;
        return HttpResponse.json(makeRun({ status: "pending" }), { status: 202 });
      }),
    );

    renderWithProviders(<SchedulesPage />);
    expect(await screen.findByText("Daily report")).toBeVisible();
    const before = screen.getByTitle(/UTC .*2026-12-10T09:00:00/).textContent;

    await user.click(screen.getByRole("button", { name: /run now daily report/i }));
    await waitFor(() => expect(runPosts).toBe(1));

    // The refreshed row still shows the same next run instant.
    await waitFor(() =>
      expect(screen.getByTitle(/UTC .*2026-12-10T09:00:00/).textContent).toBe(before),
    );
  });
});

describe("ScheduleForm", () => {
  it("shows a field error for invalid cron and does not submit", async () => {
    const user = userEvent.setup();
    mockAgentsProjects();
    const onSubmit = vi.fn(async () => {});

    renderWithProviders(
      <ScheduleForm
        agents={[{ id: AGENT_ID, name: "Reporter" }]}
        projects={[{ id: PROJECT_ID, name: "Atlas" }]}
        onSubmit={onSubmit}
        onCancel={() => {}}
      />,
    );

    await user.type(screen.getByLabelText(/Name/), "My schedule");
    await user.selectOptions(screen.getByLabelText(/Agent/), AGENT_ID);
    await user.type(screen.getByLabelText(/Objective/), "Do the thing");
    const cronInput = screen.getByLabelText(/Cron expression/);
    await user.clear(cronInput);
    await user.type(cronInput, "61 * * * *");

    expect(await screen.findByText(/minute.*61|61.*minute/i)).toBeVisible();
    await user.click(screen.getByRole("button", { name: /create schedule/i }));
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("preset buttons set the cron and submit a daily schedule payload", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn(async () => {});

    renderWithProviders(
      <ScheduleForm
        agents={[{ id: AGENT_ID, name: "Reporter" }]}
        projects={[]}
        onSubmit={onSubmit}
        onCancel={() => {}}
      />,
    );

    await user.type(screen.getByLabelText(/Name/), "Daily digest");
    await user.selectOptions(screen.getByLabelText(/Agent/), AGENT_ID);
    await user.type(screen.getByLabelText(/Objective/), "Digest the inbox");
    await user.click(screen.getByRole("button", { name: /daily at 09:00/i }));
    expect(screen.getByLabelText(/Cron expression/)).toHaveValue("0 9 * * *");
    expect(screen.getAllByText("Daily at 09:00").length).toBeGreaterThan(0);

    await user.click(screen.getByRole("button", { name: /create schedule/i }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(onSubmit).toHaveBeenCalledWith(
      expect.objectContaining({
        name: "Daily digest",
        agent_id: AGENT_ID,
        cron: "0 9 * * *",
        timezone: "UTC",
        misfire_policy: "skip",
        retry_policy: { max_attempts: 3, backoff_secs: 60 },
        enabled: true,
      }),
    );
  });
});

describe("ScheduleRuns", () => {
  it("lists runs with status/duration/error and links the task; run now posts", async () => {
    const user = userEvent.setup();
    let runs = [
      makeRun(),
      makeRun({
        id: "0192f0c0-0000-7000-8000-0000000000c2",
        status: "failed",
        scheduled_for: "2026-12-08T09:00:00Z",
        task_id: null,
        error: { code: "gateway_timeout", message: "timed out" },
        ended_at: "2026-12-08T09:00:30Z",
      }),
    ];
    let runPosts = 0;
    server.use(
      http.get(`/api/v1/schedules/${SCHEDULE_ID}/runs`, () =>
        HttpResponse.json({ items: runs, next_cursor: null }),
      ),
      http.post(`/api/v1/schedules/${SCHEDULE_ID}/run`, () => {
        runPosts += 1;
        const run = makeRun({
          id: "0192f0c0-0000-7000-8000-0000000000c3",
          status: "pending",
          task_id: TASK_ID,
          started_at: null,
          ended_at: null,
        });
        runs = [run, ...runs];
        return HttpResponse.json(run, { status: 202 });
      }),
    );

    renderWithProviders(<ScheduleRuns scheduleId={SCHEDULE_ID} />);

    expect(await screen.findAllByText("succeeded")).toHaveLength(1);
    expect(screen.getByText("failed")).toBeVisible();
    expect(screen.getByText("gateway_timeout")).toBeVisible();
    const taskLink = screen.getByRole("link", { name: /view task/i });
    expect(taskLink).toHaveAttribute("href", `/executions/${TASK_ID}`);

    await user.click(screen.getByRole("button", { name: /run now/i }));
    await waitFor(() => expect(runPosts).toBe(1));
    await waitFor(() => expect(screen.getAllByText("pending").length).toBeGreaterThan(0));
  });
});
