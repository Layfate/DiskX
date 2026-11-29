import { useState } from "react";
import { api } from "../api";
import { Badge, Empty, ErrorNote, Guarded, Loading, stateTone, when } from "../components/ui";
import { useAction, useResource } from "../state";

export function Alerts() {
  const [all, setAll] = useState(false);
  const alerts = useResource(() => api.alerts(all), [all]);
  const { busy, run } = useAction();
  return (
    <>
      <h1 tabIndex={-1}>Alerts</h1>
      <p className="muted">
        Raised by the periodic Doctor run and resolved when the check passes again. Acknowledging records that you have
        seen an alert; it stays open until the problem is fixed.
      </p>
      <label className="row">
        <input type="checkbox" checked={all} onChange={(e) => setAll(e.target.checked)} /> Show resolved alerts too
      </label>
      <ErrorNote error={alerts.error} />
      {alerts.loading && !alerts.data && <Loading what="alerts" />}
      {alerts.data?.alerts.length === 0 && <Empty>{all ? "No alerts yet." : "No open alerts."}</Empty>}
      <ul className="checks" aria-label="Alerts">
        {alerts.data?.alerts.map((a) => (
          <li key={a.id} className={`check check-${a.resolved_at ? "ok" : a.severity}`}>
            <Badge tone={a.resolved_at ? "muted" : stateTone(a.severity)}>{a.resolved_at ? "resolved" : a.severity}</Badge>{" "}
            <code>{a.key}</code> · opened {when(a.opened_at)}
            {a.resolved_at && <> · resolved {when(a.resolved_at)}</>}
            {a.acknowledged_by && <> · seen by {a.acknowledged_by}</>}
            <p>{a.summary}</p>
            {a.remedy && (
              <p className="remedy">
                <strong>What to do:</strong> {a.remedy}
              </p>
            )}
            {!a.resolved_at && !a.acknowledged_by && (
              <Guarded need="operator" disabled={busy} onClick={() => void run("Alert acknowledged", () => api.ackAlert(a.id))}>
                Acknowledge <span className="sr-only">{a.key}</span>
              </Guarded>
            )}
          </li>
        ))}
      </ul>
    </>
  );
}
