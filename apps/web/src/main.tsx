import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import App from "@/App";
import { setAuthToken } from "@/lib/api";
import "@/index.css";

// Local dev convenience: `?token=…` seeds the session bearer token so the
// shell can talk to the API without a separate sign-in step.
const token = new URLSearchParams(window.location.search).get("token");
if (token) {
  setAuthToken(token);
}

const container = document.getElementById("root");
if (!container) {
  throw new Error("Root element #root not found");
}

createRoot(container).render(
  <StrictMode>
    <App />
  </StrictMode>,
);