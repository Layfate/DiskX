// Server-sent events over fetch, so the bearer token travels in a header
// (EventSource cannot set one). Reconnects with Last-Event-ID and backoff;
// the server replays what was missed or sends `resync`, and a changed
// epoch in `hello` (a restarted server) also means "reload everything".

export interface SseMessage {
  event: string;
  id: string | null;
  data: string;
}

/** Incremental parser for the text/event-stream format. */
export class SseParser {
  private buffer = "";
  private event = "message";
  private id: string | null = null;
  private data: string[] = [];

  push(chunk: string): SseMessage[] {
    this.buffer += chunk.replace(/\r\n?/g, "\n");
    const out: SseMessage[] = [];
    let newline: number;
    while ((newline = this.buffer.indexOf("\n")) >= 0) {
      const line = this.buffer.slice(0, newline);
      this.buffer = this.buffer.slice(newline + 1);
      if (line === "") {
        if (this.data.length > 0 || this.event !== "message") {
          out.push({ event: this.event, id: this.id, data: this.data.join("\n") });
        }
        this.event = "message";
        this.data = [];
        continue;
      }
      if (line.startsWith(":")) continue;
      const colon = line.indexOf(":");
      const field = colon < 0 ? line : line.slice(0, colon);
      let value = colon < 0 ? "" : line.slice(colon + 1);
      if (value.startsWith(" ")) value = value.slice(1);
      if (field === "event") this.event = value;
      else if (field === "data") this.data.push(value);
      else if (field === "id") this.id = value;
    }
    return out;
  }
}

export interface ServerEvent {
  seq: number;
  kind: string;
  id: string;
  state: string;
  detail?: string;
}

export type StreamState = "connecting" | "live" | "reconnecting";

export interface StreamOptions {
  url: string;
  token: () => string | null;
  onEvent: (event: ServerEvent) => void;
  /** Reload all state: the stream cannot fill the gap. */
  onResync: () => void;
  onState: (state: StreamState) => void;
  fetchImpl?: typeof fetch;
  /** Delays between reconnect attempts, in milliseconds. */
  backoff?: number[];
  /** Reconnect when nothing (not even a keep-alive) arrives this long. */
  idleMs?: number;
}

const DEFAULT_BACKOFF = [500, 1000, 2000, 5000, 10000];

export class EventStream {
  private lastId: string | null = null;
  private epoch: string | null = null;
  private stopped = false;
  private controller: AbortController | null = null;
  private attempt = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(private readonly options: StreamOptions) {}

  start(): void {
    this.stopped = false;
    void this.connect();
  }

  stop(): void {
    this.stopped = true;
    this.controller?.abort();
    if (this.timer) clearTimeout(this.timer);
  }

  /** The id the next connection will resume from. */
  get position(): string | null {
    return this.lastId;
  }

  private schedule(): void {
    if (this.stopped) return;
    const backoff = this.options.backoff ?? DEFAULT_BACKOFF;
    const delay = backoff[Math.min(this.attempt, backoff.length - 1)] ?? 1000;
    this.attempt += 1;
    this.options.onState("reconnecting");
    this.timer = setTimeout(() => void this.connect(), delay);
  }

  private async connect(): Promise<void> {
    if (this.stopped) return;
    const fetchImpl = this.options.fetchImpl ?? fetch.bind(globalThis);
    const controller = new AbortController();
    this.controller = controller;
    if (this.attempt === 0) this.options.onState("connecting");
    const headers: Record<string, string> = { Accept: "text/event-stream" };
    const token = this.options.token();
    if (token) headers.Authorization = `Bearer ${token}`;
    if (this.lastId) headers["Last-Event-ID"] = this.lastId;
    let idle: ReturnType<typeof setTimeout> | null = null;
    const touch = () => {
      if (idle) clearTimeout(idle);
      idle = setTimeout(() => controller.abort(), this.options.idleMs ?? 45000);
    };
    try {
      const response = await fetchImpl(this.options.url, {
        headers,
        signal: controller.signal,
        cache: "no-store",
        credentials: "omit",
      });
      if (!response.ok || !response.body) throw new Error(`events: HTTP ${response.status}`);
      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      const parser = new SseParser();
      touch();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        touch();
        for (const message of parser.push(decoder.decode(value, { stream: true }))) {
          this.handle(message);
        }
      }
    } catch {
      // Fall through to reconnect.
    } finally {
      if (idle) clearTimeout(idle);
    }
    this.schedule();
  }

  private handle(message: SseMessage): void {
    if (message.event === "hello") {
      let epoch: string | null = null;
      try {
        epoch = (JSON.parse(message.data) as { epoch?: string }).epoch ?? null;
      } catch {
        epoch = null;
      }
      const restarted = this.epoch !== null && epoch !== this.epoch;
      this.epoch = epoch;
      this.attempt = 0;
      this.options.onState("live");
      if (restarted) {
        // A new server process: our Last-Event-ID means nothing to it.
        this.lastId = null;
        this.options.onResync();
      }
      return;
    }
    if (message.event === "resync") {
      this.lastId = null;
      this.options.onResync();
      return;
    }
    if (message.id) this.lastId = message.id;
    try {
      this.options.onEvent(JSON.parse(message.data) as ServerEvent);
    } catch {
      // Ignore malformed data; the next resync heals any gap.
    }
  }
}
