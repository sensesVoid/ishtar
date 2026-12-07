import type { ReactElement } from "react";
import { render } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";

import { EventStreamProvider } from "@/app/event-stream";

export interface RenderOptions {
  route?: string;
}

/** Render a component with the query cache, event stream, and a router. */
export function renderWithProviders(
  ui: ReactElement,
  { route = "/" }: RenderOptions = {},
) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });

  return render(
    <QueryClientProvider client={queryClient}>
      <EventStreamProvider>
        <MemoryRouter initialEntries={[route]}>{ui}</MemoryRouter>
      </EventStreamProvider>
    </QueryClientProvider>,
  );
}