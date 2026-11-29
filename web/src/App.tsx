import { useEffect, useState } from "react";
import { api, ApiError, serverBase, setServerBase, storedToken, storeToken } from "./api";
import type { Principal } from "./api";
import { AppProvider, useApp } from "./state";
import { Field } from "./components/ui";
import { Overview } from "./pages/Overview";
import { Clients } from "./pages/Clients";
import { ClientDetail } from "./pages/ClientDetail";
import { Images } from "./pages/Images";
import { Jobs } from "./pages/Jobs";
import { Doctor } from "./pages/Doctor";
import { Audit } from "./pages/Audit";
import { Operators } from "./pages/Operators";
import { Alerts } from "./pages/Alerts";
import { Backups } from "./pages/Backups";

function useHash(): string {
  const [hash, setHash] = useState(() => window.location.hash || "#/");
  useEffect(() => {
    const on = () => setHash(window.location.hash || "#/");
    window.addEventListener("hashchange", on);
    return () => window.removeEventListener("hashchange", on);
  }, []);
  return hash;
}

const NAV: { href: string; label: string; admin?: boolean }[] = [
  { href: "#/", label: "Overview" },
  { href: "#/clients", label: "Clients" },
  { href: "#/images", label: "Images" },
  { href: "#/jobs", label: "Jobs" },
  { href: "#/alerts", label: "Alerts" },
  { href: "#/doctor", label: "Doctor" },
  { href: "#/backups", label: "Backups" },
  { href: "#/audit", label: "Audit" },
  { href: "#/operators", label: "Operators", admin: true },
];

function Shell() {
  const hash = useHash();
  const { principal, stream, notices, dismiss, allowed, signOut } = useApp();
  const path = hash.replace(/^#/, "") || "/";
  const clientMatch = /^\/clients\/([0-9a-f-]{36})$/.exec(path);

  useEffect(() => {
    // Move focus to the page heading on navigation, for keyboard and
    // screen-reader users.
    document.querySelector<HTMLElement>("main h1")?.focus();
  }, [path]);

  let page;
  if (clientMatch?.[1]) page = <ClientDetail id={clientMatch[1]} />;
  else if (path === "/clients") page = <Clients />;
  else if (path === "/images") page = <Images />;
  else if (path === "/jobs") page = <Jobs />;
  else if (path === "/doctor") page = <Doctor />;
  else if (path === "/alerts") page = <Alerts />;
  else if (path === "/backups") page = <Backups />;
  else if (path === "/audit") page = <Audit />;
  else if (path === "/operators") page = <Operators />;
  else page = <Overview />;

  return (
    <div className="app">
      <a className="skip" href="#main" onClick={(e) => {
        e.preventDefault();
        document.getElementById("main")?.focus();
      }}>
        Skip to content
      </a>
      <header className="top">
        <span className="brand" aria-label="DiskX">
          <img src="./favicon.png" alt="" width="28" height="28" />
          DiskX
        </span>
        <nav aria-label="Main">
          <ul>
            {NAV.filter((n) => !n.admin || allowed("admin")).map((n) => {
              const active = n.href === "#/" ? path === "/" : path.startsWith(n.href.slice(1));
              return (
                <li key={n.href}>
                  <a href={n.href} aria-current={active ? "page" : undefined}>
                    {n.label}
                  </a>
                </li>
              );
            })}
          </ul>
        </nav>
        <div className="who">
          <span className={`stream stream-${stream}`} role="status" aria-live="polite">
            {stream === "live" ? "Live" : stream === "connecting" ? "Connecting…" : "Reconnecting…"}
          </span>
          <span>
            {principal.name} <span className="muted">({principal.role})</span>
          </span>
          <button type="button" className="btn btn-quiet" onClick={signOut}>
            Sign out
          </button>
        </div>
      </header>
      {stream === "reconnecting" && (
        <p className="banner" role="alert">
          Lost the live connection to the server. Showing the last data received; reconnecting.
        </p>
      )}
      <main id="main" tabIndex={-1}>
        {page}
      </main>
      <div className="notices" aria-live="polite">
        {notices.map((n) => (
          <div key={n.id} className={`notice notice-${n.kind}`} role={n.kind === "error" ? "alert" : "status"}>
            <span>{n.text}</span>
            <button type="button" className="btn btn-quiet" aria-label="Dismiss" onClick={() => dismiss(n.id)}>
              ×
            </button>
          </div>
        ))}
      </div>
    </div>
  );
}

function SignIn(props: { onSignedIn: (p: Principal) => void; inDesktop: boolean }) {
  const [token, setToken] = useState("");
  const [server, setServer] = useState(serverBase());
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  return (
    <main className="signin" id="main">
      <h1>Sign in to DiskX</h1>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          setBusy(true);
          setError(null);
          if (props.inDesktop || server) setServerBase(server.trim());
          api
            .whoami(token.trim())
            .then((p) => {
              storeToken(token.trim());
              props.onSignedIn(p);
            })
            .catch((err: unknown) => {
              setError(
                err instanceof ApiError && err.status === 401
                  ? "That token was not accepted."
                  : `Cannot sign in: ${err instanceof Error ? err.message : String(err)}`,
              );
            })
            .finally(() => setBusy(false));
        }}
      >
        {props.inDesktop && (
          <Field label="Server URL" hint="The admin listener, for example http://127.0.0.1:7480">
            {(id) => (
              <input
                id={id}
                type="url"
                required
                value={server}
                onChange={(e) => setServer(e.target.value)}
                placeholder="http://127.0.0.1:7480"
              />
            )}
          </Field>
        )}
        <Field label="Access token" hint="An operator token, or the bootstrap token from admin.token_file">
          {(id) => (
            <input
              id={id}
              type="password"
              autoComplete="off"
              required
              value={token}
              onChange={(e) => setToken(e.target.value)}
            />
          )}
        </Field>
        {error && (
          <p className="error" role="alert">
            {error}
          </p>
        )}
        <button type="submit" className="btn btn-primary" disabled={busy}>
          {busy ? "Signing in…" : "Sign in"}
        </button>
      </form>
    </main>
  );
}

export function App() {
  const [principal, setPrincipal] = useState<Principal | null>(null);
  const [checked, setChecked] = useState(() => !storedToken());
  const inDesktop = "__TAURI_INTERNALS__" in window || window.location.protocol === "tauri:";

  useEffect(() => {
    if (!storedToken()) return;
    api
      .whoami()
      .then(setPrincipal)
      .catch(() => storeToken(null))
      .finally(() => setChecked(true));
  }, []);

  if (!checked) return null;
  if (!principal) return <SignIn onSignedIn={setPrincipal} inDesktop={inDesktop} />;
  return (
    <AppProvider
      principal={principal}
      onSignOut={() => {
        storeToken(null);
        setPrincipal(null);
      }}
    >
      <Shell />
    </AppProvider>
  );
}
