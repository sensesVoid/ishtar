import { useEventStreamContext } from "@/app/event-stream";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";

/** Format an ISO timestamp as a short local time. */
function formatTime(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    return value;
  }
  return date.toLocaleTimeString();
}

/** Activity page: a live table of domain events from the stream. */
export function ActivityPage() {
  const { status, events } = useEventStreamContext();

  return (
    <div className="mx-auto max-w-4xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Activity</h1>
        <p className="text-sm text-muted-foreground">
          Live domain events. New events appear here without a refresh.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Event stream</CardTitle>
          <CardDescription>
            {status === "open"
              ? "Connected"
              : status === "connecting"
                ? "Connecting…"
                : "Reconnecting…"}
          </CardDescription>
        </CardHeader>
        <CardContent>
          {events.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              Waiting for events…
            </p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Type</TableHead>
                  <TableHead>Aggregate</TableHead>
                  <TableHead>Time</TableHead>
                  <TableHead>Data</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {events.map((event) => (
                  <TableRow key={event.seq} data-testid="activity-row">
                    <TableCell className="font-medium">
                      {event.type}
                    </TableCell>
                    <TableCell className="text-muted-foreground">
                      {event.aggregate.type}
                    </TableCell>
                    <TableCell className="text-muted-foreground">
                      {formatTime(event.occurred_at)}
                    </TableCell>
                    <TableCell className="max-w-xs truncate font-mono text-xs">
                      {JSON.stringify(event.data)}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
    </div>
  );
}