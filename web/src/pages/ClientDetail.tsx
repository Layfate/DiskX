import { useState } from "react";
import { api } from "../api";
import type { ActionKind, Profile, Writeback } from "../api";
import { Badge, Confirm, Empty, ErrorNote, Field, Guarded, Loading, SecretOnce, stateTone, when } from "../components/ui";
import { useAction, useApp, useResource } from "../state";

type Pending = { kind: "reset" } | { kind: "action"; action: ActionKind } | { kind: "revoke-agent" } | null;

export function ClientDetail(props: { id: string }) {
  const { id } = props;
  const { allowed } = useApp();
  const clients = useResource(api.clients);
  const images = useResource(api.images);
  const session = useResource(() => api.session(id), [id]);
  const snapshots = useResource(() => api.snapshots(id), [id]);
  const actions = useResource(() => api.actions(id), [id]);
  const fleet = useResource(api.fleet);
  const { busy, run } = useAction();
  const [pending, setPending] = useState<Pending>(null);
  const [secret, setSecret] = useState<string | null>(null);
  const [profile, setProfile] = useState<Profile>("system-disk");
  const [image, setImage] = useState("");
  const [writeback, setWriteback] = useState<Writeback>("persistent");
  const [label, setLabel] = useState("");

  const client = clients.data?.clients.find((c) => c.id === id);
  const entry = fleet.data?.clients.find((f) => f.client_id === id);
  const systemImages = (images.data?.images ?? []).filter((i) => i.kind === "system");
  const versionOf = (versionId: string | undefined) => {
    for (const img of images.data?.images ?? []) {
      const v = img.versions.find((x) => x.id === versionId);
      if (v) return `${img.name} v${v.number}`;
    }
    return versionId ?? "–";
  };

  if (clients.error) return <ErrorNote error={clients.error} />;
  if (!client) return <Loading what="client" />;

  const s = session.data?.session ?? null;
  const loggedIn = session.data?.logged_in ?? [];

  return (
    <>
      <p>
        <a href="#/clients">← Clients</a>
      </p>
      <h1 tabIndex={-1}>
        Client <span className="mono">{client.mac}</span>
      </h1>
      <div className="grid">
        <section className="panel" aria-labelledby="h-enroll">
          <h2 id="h-enroll">Enrollment and profile</h2>
          <dl className="facts">
            <dt>State</dt>
            <dd>
              <Badge tone={stateTone(client.state)}>{client.state}</Badge>
            </dd>
            <dt>Profile</dt>
            <dd>{client.profile ?? "none"}</dd>
            {client.profile === "system-disk" && (
              <>
                <dt>Image</dt>
                <dd>{systemImages.find((i) => i.id === client.image_id)?.name ?? client.image_id}</dd>
                <dt>Writeback</dt>
                <dd>{client.writeback}</dd>
              </>
            )}
            <dt>Client ID</dt>
            <dd className="mono">{client.id}</dd>
          </dl>
          {client.state === "discovered" && (
            <Guarded need="operator" disabled={busy} onClick={() => void run("Client enrolled", () => api.enroll(id))}>
              Enroll
            </Guarded>
          )}
          {client.state === "enrolled" && allowed("operator") && (
            <form
              className="stack"
              aria-label="Assign a boot profile"
              onSubmit={(e) => {
                e.preventDefault();
                const body =
                  profile === "system-disk"
                    ? { profile, image, writeback }
                    : { profile };
                void run("Profile assigned", () => api.assign(id, body));
              }}
            >
              <Field label="Profile">
                {(fid) => (
                  <select id={fid} value={profile} onChange={(e) => setProfile(e.target.value as Profile)}>
                    <option value="system-disk">system-disk</option>
                    <option value="linux-diagnostic">linux-diagnostic</option>
                  </select>
                )}
              </Field>
              {profile === "system-disk" && (
                <>
                  <Field label="Image">
                    {(fid) => (
                      <select id={fid} value={image} required onChange={(e) => setImage(e.target.value)}>
                        <option value="">Choose an image</option>
                        {systemImages.map((i) => (
                          <option key={i.id} value={i.name}>
                            {i.name}
                            {i.published_version ? ` (v${i.published_version} published)` : " (nothing published)"}
                          </option>
                        ))}
                      </select>
                    )}
                  </Field>
                  <Field label="Writeback" hint="disposable: reset every boot · persistent: kept until reset · maintenance: exclusive clone to promote">
                    {(fid) => (
                      <select id={fid} value={writeback} onChange={(e) => setWriteback(e.target.value as Writeback)}>
                        <option value="persistent">persistent</option>
                        <option value="disposable">disposable</option>
                        <option value="maintenance">maintenance</option>
                      </select>
                    )}
                  </Field>
                </>
              )}
              <button type="submit" className="btn btn-primary" disabled={busy}>
                Assign
              </button>
            </form>
          )}
        </section>

        <section className="panel" aria-labelledby="h-session">
          <h2 id="h-session">Storage session</h2>
          <ErrorNote error={session.error?.code === "storage_disabled" ? null : session.error} />
          {!s && !session.loading && <Empty>No live session. One is prepared the next time the client boots.</Empty>}
          {s && (
            <dl className="facts">
              <dt>State</dt>
              <dd>
                <Badge tone={stateTone(s.state)}>{s.state}</Badge>
              </dd>
              <dt>Version</dt>
              <dd>{versionOf(s.version_id)}</dd>
              <dt>Writeback</dt>
              <dd>{s.writeback}</dd>
              <dt>Logged in</dt>
              <dd>{session.data?.logged_in === undefined ? "unknown" : loggedIn.length ? loggedIn.join(", ") : "no"}</dd>
              <dt>Since</dt>
              <dd>{when(s.created_at)}</dd>
            </dl>
          )}
          {s && (
            <div className="row">
              <Guarded need="operator" danger disabled={busy} onClick={() => setPending({ kind: "reset" })}>
                Reset client storage
              </Guarded>
            </div>
          )}
          {s && loggedIn.length > 0 && (
            <p className="hint">A reset waits for a verified detach: shut the client down first.</p>
          )}
        </section>

        <section className="panel" aria-labelledby="h-snapshots">
          <h2 id="h-snapshots">Snapshots</h2>
          {(snapshots.data?.snapshots ?? []).length === 0 && <Empty>No snapshots.</Empty>}
          <ul className="plain">
            {(snapshots.data?.snapshots ?? []).map((snap) => (
              <li key={snap.id}>
                <Badge tone={stateTone(snap.state)}>{snap.state}</Badge> {snap.label ?? "unlabelled"} ·{" "}
                {when(snap.created_at)} · {snap.consistency}
              </li>
            ))}
          </ul>
          {s && allowed("operator") && (
            <form
              className="row"
              aria-label="Take a snapshot"
              onSubmit={(e) => {
                e.preventDefault();
                void run("Snapshot requested", () => api.snapshot(id, label));
                setLabel("");
              }}
            >
              <Field label="Snapshot label">
                {(fid) => <input id={fid} value={label} maxLength={64} onChange={(e) => setLabel(e.target.value)} />}
              </Field>
              <button type="submit" className="btn" disabled={busy}>
                Take snapshot
              </button>
            </form>
          )}
        </section>

        <section className="panel" aria-labelledby="h-fleet">
          <h2 id="h-fleet">Agent and fleet actions</h2>
          {entry?.agent_credential_issued_at ? (
            <dl className="facts">
              <dt>Agent</dt>
              <dd>
                <Badge tone={entry.online ? "ok" : "muted"}>{entry.online ? "online" : "not reporting"}</Badge>
              </dd>
              {entry.runtime && (
                <>
                  <dt>Host</dt>
                  <dd>
                    {entry.runtime.hostname} · {entry.runtime.os} {entry.runtime.os_version}
                  </dd>
                  <dt>System disk</dt>
                  <dd>{entry.runtime.system_disk ?? "unknown"}</dd>
                  <dt>Last report</dt>
                  <dd>{when(entry.runtime.last_seen_at)}</dd>
                </>
              )}
            </dl>
          ) : (
            <Empty>No agent credential. Reboot and shutdown need an agent; Wake-on-LAN does not.</Empty>
          )}
          {secret && <SecretOnce label="Agent token" value={secret} onDone={() => setSecret(null)} />}
          {client.state === "enrolled" && (
            <div className="row wrap">
              <Guarded need="operator" disabled={busy} onClick={() => setPending({ kind: "action", action: "reboot" })}>
                Reboot
              </Guarded>
              <Guarded need="operator" disabled={busy} onClick={() => setPending({ kind: "action", action: "shutdown" })}>
                Shut down
              </Guarded>
              <Guarded need="operator"
                disabled={busy}
                onClick={() => void run("Wake-on-LAN packet sent", () => api.act(id, "wake"))}
              >
                Wake
              </Guarded>
              <Guarded need="admin"
                disabled={busy}
                onClick={() =>
                  void run("Agent credential issued", () => api.issueAgent(id)).then((r) => r && setSecret(r.token))
                }
              >
                {entry?.agent_credential_issued_at ? "Replace agent credential" : "Issue agent credential"}
              </Guarded>
              {entry?.agent_credential_issued_at && (
                <Guarded need="admin" danger disabled={busy} onClick={() => setPending({ kind: "revoke-agent" })}>
                  Revoke agent
                </Guarded>
              )}
            </div>
          )}
          <h3>Recent actions</h3>
          {(actions.data?.actions ?? []).length === 0 && <Empty>None yet.</Empty>}
          <ul className="plain" aria-label="Recent actions">
            {(actions.data?.actions ?? []).slice(0, 10).map((a) => (
              <li key={a.id}>
                <Badge tone={stateTone(a.state)}>{a.state}</Badge> {a.kind} by {a.requested_by} · {when(a.created_at)}
                {a.detail && <span className="muted"> · {a.detail}</span>}
                {a.state === "queued" && allowed("operator") && (
                  <button
                    type="button"
                    className="btn btn-quiet"
                    onClick={() => void run("Action cancelled", () => api.cancelAction(a.id))}
                  >
                    Cancel <span className="sr-only">{a.kind}</span>
                  </button>
                )}
              </li>
            ))}
          </ul>
        </section>
      </div>

      <Confirm
        open={pending?.kind === "reset"}
        title="Reset this client's storage?"
        consequence={
          client.writeback === "persistent" || client.writeback === "maintenance"
            ? "The client's private writes are discarded for good. Its next boot starts again from the image."
            : "The client's private volume is discarded. Its next boot starts again from the image."
        }
        affected={[`client ${client.mac}`, s ? `session ${s.id} (${versionOf(s.version_id)})` : "no live session"]}
        confirmLabel="Reset"
        onCancel={() => setPending(null)}
        onConfirm={() => {
          setPending(null);
          void run("Reset requested", () => api.reset(id));
        }}
      />
      <Confirm
        open={pending?.kind === "action"}
        title={pending?.kind === "action" ? `${pending.action === "reboot" ? "Reboot" : "Shut down"} this client?` : ""}
        consequence="The agent carries it out at its next heartbeat. Unsaved work on the client is lost."
        affected={[`client ${client.mac}`, entry?.runtime ? `host ${entry.runtime.hostname}` : "host unknown"]}
        confirmLabel={pending?.kind === "action" && pending.action === "shutdown" ? "Shut down" : "Reboot"}
        onCancel={() => setPending(null)}
        onConfirm={() => {
          if (pending?.kind !== "action") return;
          const kind = pending.action;
          setPending(null);
          void run(`${kind === "reboot" ? "Reboot" : "Shutdown"} queued`, () => api.act(id, kind));
        }}
      />
      <Confirm
        open={pending?.kind === "revoke-agent"}
        title="Revoke this client's agent credential?"
        consequence="The agent can no longer report or collect actions until a new credential is issued."
        affected={[`client ${client.mac}`]}
        confirmLabel="Revoke"
        onCancel={() => setPending(null)}
        onConfirm={() => {
          setPending(null);
          void run("Agent credential revoked", () => api.revokeAgent(id));
        }}
      />
    </>
  );
}
