import { api } from "../api";
import { Badge, ErrorNote, Loading, when } from "../components/ui";
import { useResource } from "../state";

export function Audit() {
  const audit = useResource(api.audit);
  return (
    <>
      <h1 tabIndex={-1}>Audit log</h1>
      <ErrorNote error={audit.error} />
      {audit.loading && !audit.data && <Loading what="audit entries" />}
      {audit.data && (
        <table>
          <caption className="sr-only">Security-relevant actions, newest first</caption>
          <thead>
            <tr>
              <th scope="col">When</th>
              <th scope="col">Actor</th>
              <th scope="col">Action</th>
              <th scope="col">Outcome</th>
              <th scope="col">Resource</th>
              <th scope="col">Detail</th>
            </tr>
          </thead>
          <tbody>
            {audit.data.entries.map((e) => (
              <tr key={e.seq}>
                <td>{when(e.at)}</td>
                <td>{e.actor}</td>
                <th scope="row">{e.action}</th>
                <td>
                  <Badge tone={e.outcome === "succeeded" ? "ok" : e.outcome === "requested" ? "info" : "fail"}>
                    {e.outcome}
                  </Badge>
                </td>
                <td className="mono">{e.resource}</td>
                <td>{e.detail}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
