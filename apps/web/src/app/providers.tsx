import { useState, type ReactNode } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";

import { EventStreamProvider } from "@/app/event-stream";
import { Toaster } from "@/components/ui/sonner";

/** App-wide providers: query cache, live event stream, and toast host. */
export function Providers({ children }: { children: ReactNode }) {
  const [queryClient] = useState(
    () =>
      new QueryClient({
        defaultOptions: {
          queries: { retry: false, refetchOnWindowFocus: false },
        },
      }),
  );

  return (
    <QueryClientProvider client={queryClient}>
      <EventStreamProvider>{children}</EventStreamProvider>
      <Toaster />
    </QueryClientProvider>
  );
}