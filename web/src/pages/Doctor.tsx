import { api } from "../api";
import { Badge, ErrorNote, Guarded, Loading, stateTone } from "../components/ui";
import { useAction, useResource } from "../state";

export function Doctor() {
  const report = useResource(api.doctor);
  const { busy, run } = useAction();

  const download = async () => {
    const bundle = await api.bundle();
    const blob = new Blob([JSON.stringify(bundle, null, 2)], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = "diskora-doctor.json";
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  };

  return (
    <>
      <h1 tabIndex={-1}>Doctor</h1>
      <p className="muted">Read-only checks of the running service. Nothing here changes state.</p>
      <div className="row">
        <button type="button" className="btn" onClick={report.reload} disabled={report.loading}>
          Run checks again
        </button>
        <Guarded need="operator" disabled={busy} onClick={() => void run("Support bundle downloaded", download)}>
          Download support bundle
        </Guarded>
      </div>
      <ErrorNote error={report.error} />
      {report.loading && !report.data && <Loading what="checks" />}
      {report.data && (
        <>
          <p>
            Overall: <Badge tone={stateTone(report.data.status)}>{report.data.status}</Badge> · server{" "}
            {report.data.version}
          </p>
          <ul className="checks" aria-label="Checks">
            {report.data.checks.map((c) => (
              <li key={c.id} className={`check check-${c.status}`}>
                <Badge tone={stateTone(c.status)}>{c.status}</Badge> <code>{c.id}</code>
                <p>{c.summary}</p>
                {c.remedy && (
                  <p className="remedy">
                    <strong>What to do:</strong> {c.remedy}
                  </p>
                )}
              </li>
            ))}
          </ul>
        </>
      )}
    </>
  );
}
