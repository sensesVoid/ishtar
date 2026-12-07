import { vi } from "vitest";

type Listener = (event: MessageEvent) => void;

/**
 * Minimal `EventSource` stand-in for tests.
 *
 * It records every instance so a test can `emit` a named event to the most
 * recently mounted stream, mirroring how the browser dispatches SSE frames.
 */
export class MockEventSource {
  static instances: MockEventSource[] = [];

  readonly url: string;
  readyState = 0;
  onopen: ((event: Event) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;

  private listeners = new Map<string, Set<Listener>>();

  constructor(url: string) {
    this.url = url;
    MockEventSource.instances.push(this);
  }

  addEventListener(type: string, listener: Listener): void {
    if (!this.listeners.has(type)) {
      this.listeners.set(type, new Set());
    }
    this.listeners.get(type)!.add(listener);
  }

  removeEventListener(type: string, listener: Listener): void {
    this.listeners.get(type)?.delete(listener);
  }

  close(): void {
    this.readyState = 2;
  }

  /** Test helper: open the connection. */
  open(): void {
    this.readyState = 1;
    this.onopen?.(new Event("open"));
  }

  /** Test helper: simulate a dropped connection. */
  error(): void {
    this.readyState = 2;
    this.onerror?.(new Event("error"));
  }

  /** Test helper: dispatch a named SSE event. */
  emit(type: string, data: unknown): void {
    const message = { data: JSON.stringify(data) } as MessageEvent;
    this.listeners.get(type)?.forEach((listener) => listener(message));
    if (type === "message") {
      this.onmessage?.(message);
    }
  }
}

/** Install the mock as the global `EventSource`. */
export function installMockEventSource(): void {
  vi.stubGlobal("EventSource", MockEventSource);
}

/** Forget all instances created so far. */
export function resetMockEventSource(): void {
  MockEventSource.instances = [];
}

/** Emit an event to the most recently mounted stream. */
export function emitTestEvent(event: unknown): void {
  const instance = MockEventSource.instances.at(-1);
  if (!instance) {
    throw new Error("emitTestEvent called before any EventSource was created");
  }
  instance.emit((event as { type: string }).type, event);
}