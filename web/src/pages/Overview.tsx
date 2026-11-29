import { api } from "../api";
import { Badge, ErrorNote, Loading, bytes, stateTone } from "../components/ui";
import { useResource } from "../state";

function Meter(props: { label: string; value: number; limit: number }) {
  const share = Math.min(100, (props.value / props.limit) * 100);
  const tone = props.value >= props.limit ? "fail" : props.value >= props.limit * 0.9 ? "warn" : "ok";
  return (
    <div className="meter">
      <div className="meter-label">
        <span>{props.label}</span>
        <span>
          {props.value.toFixed(1)}% of a {props.limit.toFixed(0)}% limit
        </span>
      </div>
      <div
        className={`meter-bar meter-${tone}`}
        role="meter"
        aria-label={props.label}
        aria-valuemin={0}
        aria-valuemax={props.limit}
        aria-valuenow={Number(props.value.toFixed(1))}
      >
        <span style={{ width: `${share}%` }} />
      </div>
    </div>
  );
}

export function Overview() {
  const health = useResource(api.health);
  const doctor = useResource(api.doctor);
  const storage = useResource(api.storage);
  const clients = useResource(api.clients);
  const fleet = useResource(api.fleet);

  const enrolled = clients.data?.clients.filter((c) => c.state === "enrolled").length ?? 0;
  const discovered = clients.data?.clients.filter((c) => c.state === "discovered").length ?? 0;
  const online = fleet.data?.clients.filter((c) => c.online).length ?? 0;
  const problems = doctor.data?.checks.filter((c) => c.status === "warn" || c.status === "fail") ?? [];

  return (
    <>
      <h1 tabIndex={-1}>Overview</h1>
      <div className="grid">
        <section className="panel" aria-labelledby="h-service">
          <h2 id="h-service">Service</h2>
          {health.loading && !health.data && <Loading what="readiness" />}
          <ErrorNote error={health.error} />
          {health.data && (
            <dl className="facts">
              <dt>Status</dt>
              <dd>
                <Badge tone={stateTone(health.data.status === "ready" ? "ok" : "fail")}>{health.data.status}</Badge>
              </dd>
              <dt>Catalog</dt>
              <dd>{health.data.catalog}</dd>
              <dt>Boot</dt>
              <dd>{health.data.boot}</dd>
              <dt>Storage</dt>
              <dd>{health.data.storage}</dd>
              {health.data.detail && (
                <>
                  <dt>Detail</dt>
                  <dd>{health.data.detail}</dd>
                </>
              )}
            </dl>
          )}
        </section>
        <section className="panel" aria-labelledby="h-clients">
          <h2 id="h-clients">Clients</h2>
          {clients.data ? (
            <dl className="facts">
              <dt>Enrolled</dt>
              <dd>{enrolled}</dd>
              <dt>Waiting for enrollment</dt>
              <dd>{discovered}</dd>
              <dt>Agents online</dt>
              <dd>{fleet.data ? online : "–"}</dd>
            </dl>
          ) : (
            <Loading what="clients" />
          )}
          <a href="#/clients">Manage clients</a>
        </section>
        <section className="panel" aria-labelledby="h-pool">
          <h2 id="h-pool">Thin pool</h2>
          {storage.error?.code === "storage_disabled" ? (
            <p className="muted">Storage is not configured.</p>
          ) : (
            <ErrorNote error={storage.error} />
          )}
          {storage.data && (
            <>
              <p>
                {storage.data.pool.volume_group}/{storage.data.pool.thin_pool}, {bytes(storage.data.pool.size_bytes)}
                {storage.data.admitting ? "" : " — new allocations are refused"}
              </p>
              <Meter label="Data" value={storage.data.pool.data_percent} limit={storage.data.max_data_percent} />
              <Meter
                label="Metadata"
                value={storage.data.pool.metadata_percent}
                limit={storage.data.max_metadata_percent}
              />
            </>
          )}
        </section>
        <section className="panel" aria-labelledby="h-doctor">
          <h2 id="h-doctor">Doctor</h2>
          {doctor.data ? (
            <>
              <p>
                <Badge tone={stateTone(doctor.data.status)}>{doctor.data.status}</Badge>{" "}
                {problems.length === 0 ? "No problems found." : `${problems.length} need attention.`}
              </p>
              <ul className="plain">
                {problems.slice(0, 4).map((c) => (
                  <li key={c.id}>
                    <Badge tone={stateTone(c.status)}>{c.status}</Badge> {c.summary}
                  </li>
                ))}
              </ul>
            </>
          ) : (
            <Loading what="checks" />
          )}
          <a href="#/doctor">Open Doctor</a>
        </section>
      </div>
    </>
  );
}
