import "@testing-library/jest-dom/vitest";

import { afterAll, afterEach, beforeAll } from "vitest";

import { server } from "@/test/server";
import {
  installMockEventSource,
  resetMockEventSource,
} from "@/test/mock-event-source";

// The event stream is exercised through a mock EventSource in unit tests.
installMockEventSource();

beforeAll(() => server.listen({ onUnhandledRequest: "error" }));

afterEach(() => {
  server.resetHandlers();
  resetMockEventSource();
  sessionStorage.clear();
});

afterAll(() => server.close());