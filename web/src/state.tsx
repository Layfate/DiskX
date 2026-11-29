import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { ApiError, serverBase, storedToken } from "./api";
import type { Principal, Role } from "./api";
import { can } from "./api";
import { EventStream } from "./sse";
import type { ServerEvent, StreamState } from "./sse";

interface Notice {
  id: number;
  kind: "ok" | "error";
  text: string;
}

interface AppState {
  principal: Principal;
  /** Bumped on every server event and resync: views reload when it moves. */
  generation: number;
  stream: StreamState;
  lastEvent: ServerEvent | null;
  notices: Notice[];
  notify: (kind: Notice["kind"], text: string) => void;
  dismiss: (id: number) => void;
  allowed: (role: Role) => boolean;
  signOut: () => void;
}

const Ctx = createContext<AppState | null>(null);

export function useApp(): AppState {
  const value = useContext(Ctx);
  if (!value) throw new Error("useApp outside AppProvider");
  return value;
}

export function AppProvider(props: { principal: Principal; onSignOut: () => void; children: ReactNode }) {
  const [generation, setGeneration] = useState(0);
  const [stream, setStream] = useState<StreamState>("connecting");
  const [lastEvent, setLastEvent] = useState<ServerEvent | null>(null);
  const [notices, setNotices] = useState<Notice[]>([]);
  const nextId = useRef(1);
  const pending = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Coalesce bursts of events into one reload.
  const bump = useCallback(() => {
    if (pending.current) return;
    pending.current = setTimeout(() => {
      pending.current = null;
      setGeneration((g) => g + 1);
    }, 150);
  }, []);

  useEffect(() => {
    const es = new EventStream({
      url: `${serverBase()}/api/v1/events`,
      token: storedToken,
      onEvent: (event) => {
        setLastEvent(event);
        bump();
      },
      onResync: bump,
      onState: setStream,
    });
    es.start();
    return () => es.stop();
  }, [bump]);

  const notify = useCallback((kind: Notice["kind"], text: string) => {
    const id = nextId.current++;
    setNotices((n) => [...n.slice(-4), { id, kind, text }]);
    if (kind === "ok") setTimeout(() => setNotices((n) => n.filter((x) => x.id !== id)), 6000);
  }, []);
  const dismiss = useCallback((id: number) => setNotices((n) => n.filter((x) => x.id !== id)), []);
  const allowed = useCallback((role: Role) => can(props.principal, role), [props.principal]);

  return (
    <Ctx.Provider
      value={{
        principal: props.principal,
        generation,
        stream,
        lastEvent,
        notices,
        notify,
        dismiss,
        allowed,
        signOut: props.onSignOut,
      }}
    >
      {props.children}
    </Ctx.Provider>
  );
}

export interface Resource<T> {
  data: T | null;
  error: ApiError | null;
  loading: boolean;
  reload: () => void;
}

/** Fetches on mount, whenever `deps` change, and after server events. */
export function useResource<T>(fetcher: () => Promise<T>, deps: unknown[] = []): Resource<T> {
  const { generation } = useApp();
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<ApiError | null>(null);
  const [settled, setSettled] = useState(false);
  const [manual, setManual] = useState(0);
  const fetcherRef = useRef(fetcher);
  // Declared before the fetch effect, so it runs first.
  useEffect(() => {
    fetcherRef.current = fetcher;
  });

  useEffect(() => {
    let live = true;
    fetcherRef
      .current()
      .then((value) => {
        if (!live) return;
        setData(value);
        setError(null);
      })
      .catch((err: unknown) => {
        if (!live) return;
        setError(err instanceof ApiError ? err : new ApiError(0, "error", String(err)));
      })
      .finally(() => {
        if (live) setSettled(true);
      });
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [generation, manual, ...deps]);

  // Data stays on screen while a reload is in flight.
  return { data, error, loading: !settled, reload: () => setManual((m) => m + 1) };
}

/** Runs a mutation, reporting success or the API's error message. */
export function useAction() {
  const { notify } = useApp();
  const [busy, setBusy] = useState(false);
  const run = useCallback(
    async <T,>(label: string, fn: () => Promise<T>): Promise<T | undefined> => {
      setBusy(true);
      try {
        const result = await fn();
        notify("ok", label);
        return result;
      } catch (err) {
        const message = err instanceof ApiError ? `${err.message} (${err.code})` : String(err);
        notify("error", `${label} failed: ${message}`);
        return undefined;
      } finally {
        setBusy(false);
      }
    },
    [notify],
  );
  return { busy, run };
}
