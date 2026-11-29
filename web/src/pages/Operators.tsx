import { useState } from "react";
import { api } from "../api";
import type { Operator, Role } from "../api";
import { Badge, Confirm, ErrorNote, Field, Loading, SecretOnce, when } from "../components/ui";
import { useAction, useApp, useResource } from "../state";

export function Operators() {
  const { allowed } = useApp();
  const operators = useResource(api.operators);
  const { busy, run } = useAction();
  const [name, setName] = useState("");
  const [role, setRole] = useState<Role>("operator");
  const [expires, setExpires] = useState("");
  const [secret, setSecret] = useState<{ name: string; token: string } | null>(null);
  const [revoke, setRevoke] = useState<Operator | null>(null);

  if (!allowed("admin")) {
    return (
      <>
        <h1 tabIndex={-1}>Operators</h1>
        <p>Managing operators needs the admin role.</p>
      </>
    );
  }

  return (
    <>
      <h1 tabIndex={-1}>Operators</h1>
      {secret && <SecretOnce label={`Token for ${secret.name}`} value={secret.token} onDone={() => setSecret(null)} />}
      <form
        className="panel row wrap"
        aria-label="Create an operator"
        onSubmit={(e) => {
          e.preventDefault();
          const at = expires ? new Date(expires).toISOString() : undefined;
          void run(`Operator ${name} created`, () => api.createOperator(name, role, at)).then((r) => {
            if (r) {
              setSecret({ name: r.operator.name, token: r.token });
              setName("");
            }
          });
        }}
      >
        <Field label="Name" hint="a-z, 0-9, '.', '_', '-'">
          {(id) => <input id={id} required pattern="[a-z0-9._-]{1,64}" value={name} onChange={(e) => setName(e.target.value)} />}
        </Field>
        <Field label="Role">
          {(id) => (
            <select id={id} value={role} onChange={(e) => setRole(e.target.value as Role)}>
              <option value="viewer">viewer — read only</option>
              <option value="operator">operator — runs the fleet</option>
              <option value="admin">admin — accounts and recovery</option>
            </select>
          )}
        </Field>
        <Field label="Expires (optional)">
          {(id) => <input id={id} type="datetime-local" value={expires} onChange={(e) => setExpires(e.target.value)} />}
        </Field>
        <button type="submit" className="btn btn-primary" disabled={busy}>
          Create operator
        </button>
      </form>
      <ErrorNote error={operators.error} />
      {operators.loading && !operators.data && <Loading what="operators" />}
      {operators.data && (
        <table>
          <caption className="sr-only">Operators</caption>
          <thead>
            <tr>
              <th scope="col">Name</th>
              <th scope="col">Role</th>
              <th scope="col">Expires</th>
              <th scope="col">State</th>
              <th scope="col">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {operators.data.operators.map((o) => (
              <tr key={o.id}>
                <th scope="row">{o.name}</th>
                <td>{o.role}</td>
                <td>{o.expires_at ? when(o.expires_at) : "never"}</td>
                <td>
                  <Badge tone={o.revoked_at ? "muted" : "ok"}>{o.revoked_at ? "revoked" : "active"}</Badge>
                </td>
                <td className="row">
                  {!o.revoked_at && (
                    <>
                      <button
                        type="button"
                        className="btn"
                        disabled={busy}
                        onClick={() =>
                          void run(`Token of ${o.name} rotated`, () => api.rotateOperator(o.id)).then(
                            (r) => r && setSecret({ name: r.operator.name, token: r.token }),
                          )
                        }
                      >
                        Rotate <span className="sr-only">{o.name}</span>
                      </button>
                      <button type="button" className="btn btn-danger" disabled={busy} onClick={() => setRevoke(o)}>
                        Revoke <span className="sr-only">{o.name}</span>
                      </button>
                    </>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <Confirm
        open={revoke !== null}
        title={`Revoke ${revoke?.name ?? ""}?`}
        consequence="The token stops working at once. Revocation cannot be undone; create a new operator instead."
        affected={[`operator ${revoke?.name ?? ""} (${revoke?.role ?? ""})`]}
        confirmLabel="Revoke"
        onCancel={() => setRevoke(null)}
        onConfirm={() => {
          const o = revoke;
          setRevoke(null);
          if (o) void run(`Operator ${o.name} revoked`, () => api.revokeOperator(o.id));
        }}
      />
    </>
  );
}
