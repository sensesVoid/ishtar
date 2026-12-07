import { createContext, useContext, type ReactNode } from "react";

import {
  useEventStream,
  type UseEventStreamResult,
} from "@/hooks/use-event-stream";

const EventStreamContext = createContext<UseEventStreamResult | null>(null);

/** Provides a single shared live event stream to the whole app. */
export function EventStreamProvider({ children }: { children: ReactNode }) {
  const stream = useEventStream();
  return (
    <EventStreamContext.Provider value={stream}>
      {children}
    </EventStreamContext.Provider>
  );
}

/** Access the shared live event stream. */
export function useEventStreamContext(): UseEventStreamResult {
  const context = useContext(EventStreamContext);
  if (!context) {
    throw new Error(
      "useEventStreamContext must be used within an EventStreamProvider",
    );
  }
  return context;
}