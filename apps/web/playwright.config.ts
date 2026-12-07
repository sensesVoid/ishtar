import { defineConfig, devices } from "@playwright/test";

// The smoke test runs against the real Rust API + Postgres and the Vite dev
// server. Both are started on demand and reused if already running.
export default defineConfig({
  testDir: "./e2e",
  fullyParallel: false,
  workers: 1,
  reporter: "list",
  use: {
    baseURL: "http://localhost:5173",
    trace: "on-first-retry",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
  webServer: [
    {
      // Deterministic fake OpenCode gateway for the chat spec (COR-04);
      // the API is pointed at it via OPENCODE_BASE_URL below.
      command: "node e2e/fake-opencode.mjs",
      url: "http://127.0.0.1:4099/health",
      reuseExistingServer: true,
      timeout: 30_000,
      env: { FAKE_OPENCODE_PORT: "4099" },
    },
    {
      command: "cargo run -p ishtar-server",
      url: "http://127.0.0.1:3001/api/v1/health",
      reuseExistingServer: true,
      timeout: 180_000,
      env: {
        DATABASE_URL: "postgres://ishtar:ishtar@localhost:5432/ishtar",
        ISHTAR_AUTH_TOKEN: "test-token",
        ISHTAR_ENV: "dev",
        OPENCODE_BASE_URL: "http://127.0.0.1:4099",
      },
    },
    {
      command: "pnpm dev",
      url: "http://localhost:5173",
      reuseExistingServer: true,
      timeout: 120_000,
    },
  ],
});