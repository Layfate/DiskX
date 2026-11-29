import { useState } from "react";
import { api } from "../api";
import type { ImageView } from "../api";
import { Badge, Confirm, Empty, ErrorNote, Field, Guarded, Loading, bytes, stateTone, when } from "../components/ui";
import { useAction, useApp, useResource } from "../state";

function ImagePanel(props: { image: ImageView }) {
  const { image } = props;
  const { allowed } = useApp();
  const { busy, run } = useAction();
  const [path, setPath] = useState("");
  const [format, setFormat] = useState("raw");
  const [osBuild, setOsBuild] = useState("");
  const [note, setNote] = useState("");
  const [confirmRollback, setConfirmRollback] = useState(false);
  const [retire, setRetire] = useState<number | null>(null);
  const hasPublished = image.published_version !== null;

  return (
    <section className="panel" aria-labelledby={`img-${image.id}`}>
      <h2 id={`img-${image.id}`}>
        {image.name} <Badge tone="muted">{image.kind}</Badge>
      </h2>
      <p>
        {hasPublished ? (
          <>
            Published: <strong>version {image.published_version}</strong>
          </>
        ) : (
          "Nothing published yet."
        )}
      </p>
      {image.versions.length === 0 ? (
        <Empty>No versions. Import one below.</Empty>
      ) : (
        <table>
          <caption className="sr-only">Versions of {image.name}</caption>
          <thead>
            <tr>
              <th scope="col">Version</th>
              <th scope="col">State</th>
              <th scope="col">Size</th>
              <th scope="col">Build</th>
              <th scope="col">Created</th>
              <th scope="col">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {image.versions.map((v) => (
              <tr key={v.id}>
                <th scope="row">v{v.number}</th>
                <td>
                  <Badge tone={stateTone(v.state)}>{v.state}</Badge>
                </td>
                <td>{bytes(v.virtual_size)}</td>
                <td>{v.os_build ?? "–"}</td>
                <td>{when(v.created_at)}</td>
                <td className="row">
                  {v.state === "validated" && (
                    <Guarded need="operator"
                      disabled={busy}
                      onClick={() => void run(`Publishing ${image.name} v${v.number}`, () => api.publish(image.name, v.number))}
                    >
                      Publish <span className="sr-only">v{v.number}</span>
                    </Guarded>
                  )}
                  {v.state === "validated" && (
                    <Guarded need="operator" danger disabled={busy} onClick={() => setRetire(v.number)}>
                      Retire <span className="sr-only">v{v.number}</span>
                    </Guarded>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {allowed("operator") && (
        <form
          className="stack"
          aria-label={`Add a version to ${image.name}`}
          onSubmit={(e) => {
            e.preventDefault();
            const job = hasPublished && image.kind === "game"
              ? api.updateImage(image.name, { path, note: note || undefined })
              : api.importImage({ image: image.name, path, format, os_build: osBuild || undefined, note: note || undefined });
            void run(`Import into ${image.name} started`, () => job);
          }}
        >
          <h3>{hasPublished && image.kind === "game" ? "Stage an incremental update" : "Import a version"}</h3>
          <Field label="Source path on the server" hint="Inside one of the helper's import_dirs">
            {(id) => <input id={id} required value={path} onChange={(e) => setPath(e.target.value)} className="mono" />}
          </Field>
          {!(hasPublished && image.kind === "game") && (
            <>
              <Field label="Format">
                {(id) => (
                  <select id={id} value={format} onChange={(e) => setFormat(e.target.value)}>
                    <option value="raw">RAW</option>
                    <option value="vhd">VHD</option>
                    <option value="vhdx">VHDX</option>
                    {image.kind === "system" && <option value="wim">WIM</option>}
                  </select>
                )}
              </Field>
              <Field label="OS build (optional)">
                {(id) => <input id={id} value={osBuild} onChange={(e) => setOsBuild(e.target.value)} />}
              </Field>
            </>
          )}
          <Field label="Note (optional)">
            {(id) => <input id={id} value={note} onChange={(e) => setNote(e.target.value)} />}
          </Field>
          <div className="row">
            <button type="submit" className="btn btn-primary" disabled={busy}>
              Start import
            </button>
            {image.publications.length > 1 && (
              <Guarded need="operator" danger disabled={busy} onClick={() => setConfirmRollback(true)}>
                Roll back
              </Guarded>
            )}
          </div>
        </form>
      )}
      <Confirm
        open={confirmRollback}
        title={`Roll back ${image.name}?`}
        consequence="The published pointer returns to the version that was live before. Running clients keep their version until they reboot."
        affected={[`image ${image.name}`, `published version ${image.published_version ?? "none"}`]}
        confirmLabel="Roll back"
        onCancel={() => setConfirmRollback(false)}
        onConfirm={() => {
          setConfirmRollback(false);
          void run(`Rollback of ${image.name} requested`, () => api.rollback(image.name));
        }}
      />
      <Confirm
        open={retire !== null}
        title={`Retire ${image.name} v${retire ?? ""}?`}
        consequence="A retired version can no longer be published or booted, and its volume is removed when nothing references it."
        affected={[`image ${image.name}`, `version ${retire ?? ""}`]}
        confirmLabel="Retire"
        onCancel={() => setRetire(null)}
        onConfirm={() => {
          const n = retire;
          setRetire(null);
          if (n !== null) void run(`Retire of v${n} requested`, () => api.retire(image.name, n));
        }}
      />
    </section>
  );
}

export function Images() {
  const images = useResource(api.images);
  const { allowed } = useApp();
  const { busy, run } = useAction();
  const [name, setName] = useState("");
  const [kind, setKind] = useState<"system" | "game">("system");

  return (
    <>
      <h1 tabIndex={-1}>Images</h1>
      {images.error?.code === "storage_disabled" ? (
        <p className="muted">Storage is not configured on this server.</p>
      ) : (
        <ErrorNote error={images.error} />
      )}
      {allowed("operator") && !images.error && (
        <form
          className="panel row wrap"
          aria-label="Create an image"
          onSubmit={(e) => {
            e.preventDefault();
            void run(`Image ${name} created`, () => api.createImage(name, kind)).then(() => setName(""));
          }}
        >
          <Field label="New image name">
            {(id) => (
              <input id={id} required pattern="[a-z0-9][a-z0-9._-]*" value={name} onChange={(e) => setName(e.target.value)} />
            )}
          </Field>
          <Field label="Kind">
            {(id) => (
              <select id={id} value={kind} onChange={(e) => setKind(e.target.value as "system" | "game")}>
                <option value="system">system</option>
                <option value="game">game</option>
              </select>
            )}
          </Field>
          <button type="submit" className="btn btn-primary" disabled={busy}>
            Create image
          </button>
        </form>
      )}
      {images.loading && !images.data && <Loading what="images" />}
      {images.data?.images.length === 0 && <Empty>No images yet.</Empty>}
      {images.data?.images.map((image) => <ImagePanel key={image.id} image={image} />)}
    </>
  );
}
