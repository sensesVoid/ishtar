import { cn } from "@/lib/utils";

/**
 * AUT-05 timestamp rendering: local time as the visible text, the
 * exact UTC instant as the tooltip (`title`) and `dateTime`. The
 * server stays UTC; nothing here converts stored values.
 */
export function Timestamp({
  value,
  fallback = "—",
  className,
}: {
  value: string | null | undefined;
  fallback?: string;
  className?: string;
}) {
  if (!value) return <span className={cn("text-muted-foreground", className)}>{fallback}</span>;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    return <span className={cn("text-muted-foreground", className)}>{value}</span>;
  }
  const utc = date.toISOString();
  return (
    <time dateTime={utc} title={`UTC ${utc}`} className={className}>
      {date.toLocaleString()}
    </time>
  );
}
