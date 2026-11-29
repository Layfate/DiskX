import { api } from "../api";
import { Empty, ErrorNote, Guarded, Loading, bytes, when } from "../components/ui";
import { useAction, useResource } from "../state";

export function Backups() {
  const list = useResource(api.backups);
  const { busy, run } = useAction();
  return (
    <>
      <h1 tabIndex={-1}>Backups</h1>
      <p className="muted">
        A backup set is a consistent copy of the catalog and every validated or published image version, with a
        manifest of their digests. Restore one onto an empty server with <code>diskora-server restore --from</code>.
        Client private volumes and snapshots are not included.
      </p>
      <ErrorNote error={list.error} />
      {list.data && (
        <p>
          Directory: <code>{list.data.dir ?? "not configured ([backup] in the server configuration)"}</code>
          {list.data.max_age_hours !== null && <> · Doctor warns after {list.data.max_age_hours} hours</>}
        </p>
      )}
      {list.data?.dir && (
        <Guarded need="admin" disabled={busy} onClick={() => void run("Backup started", api.createBackup)}>
          Create backup now
        </Guarded>
      )}
      {list.loading && !list.data && <Loading what="backups" />}
      {list.data?.backups.length === 0 && <Empty>No backups yet.</Empty>}
      {list.data && list.data.backups.length > 0 && (
        <table>
          <caption className="sr-only">Backup sets, newest first</caption>
          <thead>
            <tr>
              <th scope="col">Created</th>
              <th scope="col">Set</th>
              <th scope="col">Versions</th>
              <th scope="col">Image data</th>
            </tr>
          </thead>
          <tbody>
            {list.data.backups.map((b) => (
              <tr key={b.id}>
                <td>{when(b.created_at)}</td>
                <th scope="row" className="mono">
                  {b.prefix}
                </th>
                <td>{b.versions}</td>
                <td>{bytes(b.bytes)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
