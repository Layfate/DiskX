import { api } from "../api";
import { Badge, Empty, ErrorNote, Guarded, Loading, stateTone, when } from "../components/ui";
import { useAction, useResource } from "../state";

export function Jobs() {
  const jobs = useResource(api.jobs);
  const { busy, run } = useAction();
  return (
    <>
      <h1 tabIndex={-1}>Jobs</h1>
      {jobs.error?.code === "storage_disabled" ? <p className="muted">Storage is not configured.</p> : <ErrorNote error={jobs.error} />}
      {jobs.loading && !jobs.data && <Loading what="jobs" />}
      {jobs.data?.jobs.length === 0 && <Empty>No jobs yet.</Empty>}
      {jobs.data && jobs.data.jobs.length > 0 && (
        <table>
          <caption className="sr-only">Recent jobs, newest first</caption>
          <thead>
            <tr>
              <th scope="col">Kind</th>
              <th scope="col">State</th>
              <th scope="col">Progress</th>
              <th scope="col">Resource</th>
              <th scope="col">By</th>
              <th scope="col">Created</th>
              <th scope="col">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {jobs.data.jobs.map((j) => (
              <tr key={j.id}>
                <th scope="row">{j.kind}</th>
                <td>
                  <Badge tone={stateTone(j.state)}>{j.state}</Badge>
                  {j.error_code && (
                    <div className="muted">
                      <code>{j.error_code}</code> {j.error_message}
                    </div>
                  )}
                </td>
                <td>
                  {j.progress_total > 0 ? (
                    <progress max={j.progress_total} value={j.progress_done} aria-label={`${j.kind} progress`} />
                  ) : (
                    "–"
                  )}
                </td>
                <td className="mono">{j.resource}</td>
                <td>{j.actor}</td>
                <td>{j.not_before ? `scheduled ${when(j.not_before)}` : when(j.created_at)}</td>
                <td>
                  {(j.state === "queued" || j.state === "running") && (
                    <Guarded need="operator" disabled={busy} onClick={() => void run("Cancel requested", () => api.cancelJob(j.id))}>
                      Cancel <span className="sr-only">{j.kind}</span>
                    </Guarded>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
