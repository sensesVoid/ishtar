import { Component, type ErrorInfo, type ReactNode } from "react";

import { CalloutView } from "./components/Callout";

/** Structured report emitted when the renderer throws (GUI-03 boundary). */
export interface OpenUiBoundaryErrorReport {
  messageId?: string;
  /** Always "render": the failure came from React rendering, not parsing. */
  source: "render";
  /** Machine-readable error name (`Error.name`, e.g. "Error"). */
  name: string;
  /** Human-readable error message. */
  message: string;
}

export type OpenUiBoundaryErrorHandler = (report: OpenUiBoundaryErrorReport) => void;

export interface OpenUiBoundaryProps {
  children: ReactNode;
  /** Message the generated UI belongs to; threaded into error reports. */
  messageId?: string;
  /** Raw OpenUI Lang source, offered behind the fallback disclosure. */
  source?: string;
  /**
   * When this value changes the boundary retries its children (e.g. the
   * throttled response changed). Unchanged values keep the fallback.
   */
  resetKey?: string | number;
  /** Receives the structured error report instead of the throw escaping. */
  onError?: OpenUiBoundaryErrorHandler;
}

interface OpenUiBoundaryState {
  error: Error | null;
}

/**
 * The raw OpenUI Lang behind a "Show source" disclosure (GUI-03 debugging
 * affordance). The source is rendered as text, never as HTML.
 */
export function OpenUiSourceDisclosure({
  source,
  summary = "Show source",
}: {
  source: string;
  summary?: string;
}) {
  return (
    <details data-testid="openui-source" className="mt-2">
      <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
        {summary}
      </summary>
      <pre
        data-testid="openui-source-text"
        className="mt-1 max-h-64 overflow-auto whitespace-pre-wrap rounded-md bg-muted p-3 font-mono text-xs"
      >
        {source}
      </pre>
    </details>
  );
}

/**
 * Error boundary around the OpenUI renderer (GUI-03). A renderer (or
 * component) exception is caught here, reported structurally via
 * `onError`, and replaced with a Callout fallback — it never takes down
 * the surrounding transcript.
 */
export class OpenUiBoundary extends Component<OpenUiBoundaryProps, OpenUiBoundaryState> {
  state: OpenUiBoundaryState = { error: null };

  static getDerivedStateFromError(error: unknown): OpenUiBoundaryState {
    return { error: error instanceof Error ? error : new Error(String(error)) };
  }

  componentDidCatch(error: unknown, _info: ErrorInfo): void {
    const normalized = error instanceof Error ? error : new Error(String(error));
    this.props.onError?.({
      messageId: this.props.messageId,
      source: "render",
      name: normalized.name,
      message: normalized.message,
    });
  }

  componentDidUpdate(prevProps: OpenUiBoundaryProps): void {
    if (
      this.state.error != null &&
      prevProps.resetKey !== undefined &&
      prevProps.resetKey !== this.props.resetKey
    ) {
      this.setState({ error: null });
    }
  }

  render(): ReactNode {
    const { error } = this.state;
    if (error == null) {
      return this.props.children;
    }
    return (
      <div data-testid="openui-render-error">
        <CalloutView
          tone="error"
          title="This generated interface could not be displayed"
          text={error.message}
        />
        {this.props.source != null ? (
          <OpenUiSourceDisclosure source={this.props.source} />
        ) : null}
      </div>
    );
  }
}
