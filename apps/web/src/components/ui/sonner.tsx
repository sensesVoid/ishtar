import { Toaster as SonnerToaster } from "sonner";

/** App-wide toast host, styled to match the shadcn theme. */
export function Toaster() {
  return <SonnerToaster richColors position="top-right" closeButton />;
}