import { api } from "../api";
import { Badge, Empty, ErrorNote, Guarded, Loading, stateTone } from "../components/ui";
import { useAction, useResource } from "../state";

export function Clients() {
  const clients = useResource(api.clients);
  const fleet = useResource(api.fleet);
  const images = useResource(api.images);
  const { busy, run } = useAction();

  const fleetBy = new Map((fleet.data?.clients ?? []).map((f) => [f.client_id, f]));
  const imageName = new Map((images.data?.images ?? []).map((i) => [i.id, i.name]));

  return (
    <>
      <h1 tabIndex={-1}>Clients</h1>
      <p className="muted">
        A client appears here the first time its firmware asks for a boot script. Enroll it before giving it a profile.
      </p>
      <ErrorNote error={clients.error} />
      {clients.loading && !clients.data && <Loading what="clients" />}
      {clients.data && clients.data.clients.length === 0 && (
        <Empty>No client has asked to boot yet.</Empty>
      )}
      {clients.data && clients.data.clients.length > 0 && (
        <table>
          <caption className="sr-only">Known clients</caption>
          <thead>
            <tr>
              <th scope="col">MAC</th>
              <th scope="col">State</th>
              <th scope="col">Profile</th>
              <th scope="col">Agent</th>
              <th scope="col">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {clients.data.clients.map((c) => {
              const f = fleetBy.get(c.id);
              return (
                <tr key={c.id}>
                  <th scope="row">
                    <a href={`#/clients/${c.id}`} className="mono">
                      {c.mac}
                    </a>
                  </th>
                  <td>
                    <Badge tone={stateTone(c.state)}>{c.state}</Badge>
                  </td>
                  <td>
                    {c.profile ?? "none"}
                    {c.profile === "system-disk" && c.image_id && (
                      <span className="muted">
                        {" "}
                        · {imageName.get(c.image_id) ?? "image"} · {c.writeback}
                      </span>
                    )}
                  </td>
                  <td>
                    {!f?.agent_credential_issued_at
                      ? "none"
                      : f.online
                        ? `online · ${f.runtime?.hostname ?? ""}`
                        : "not reporting"}
                  </td>
                  <td>
                    {c.state === "discovered" && (
                      <Guarded need="operator"
                        disabled={busy}
                        onClick={() => void run(`Enrolled ${c.mac}`, () => api.enroll(c.id))}
                      >
                        Enroll <span className="sr-only">{c.mac}</span>
                      </Guarded>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}
    </>
  );
}
