import { spawn, spawnSync } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { existsSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";

export interface DevInfo {
  admin: string;
  ui: string;
  boot: string;
  agents: string;
  control: string;
  token: string;
}

const root = path.resolve(import.meta.dirname, "..", "..");
const exe = path.join(root, "target", "debug", "examples", process.platform === "win32" ? "devserver.exe" : "devserver");

let built = false;
function build() {
  if (built) return;
  const r = spawnSync("cargo", ["build", "-q", "-p", "diskora-server", "--example", "devserver"], {
    cwd: root,
    stdio: "inherit",
  });
  if (r.status !== 0) throw new Error("cannot build the devserver");
  if (!existsSync(path.join(root, "web", "dist", "index.html"))) throw new Error("run `pnpm build` first");
  built = true;
}

export class DevServer {
  private child: ChildProcess | null = null;
  info!: DevInfo;
  readonly stateDir = mkdtempSync(path.join(tmpdir(), "diskora-e2e-"));

  async start(): Promise<DevInfo> {
    build();
    const child = spawn(exe, ["--ui", path.join(root, "web", "dist"), "--state-dir", this.stateDir], {
      cwd: root,
      stdio: ["ignore", "pipe", "inherit"],
      env: { ...process.env, RUST_LOG: process.env.RUST_LOG ?? "warn" },
    });
    this.child = child;
    const line = await new Promise<string>((resolve, reject) => {
      const rl = createInterface({ input: child.stdout! });
      rl.once("line", resolve);
      child.once("exit", (code) => reject(new Error(`devserver exited with ${code}`)));
    });
    this.info = JSON.parse(line) as DevInfo;
    return this.info;
  }

  async stop(): Promise<void> {
    const child = this.child;
    if (!child || child.exitCode !== null) return;
    await new Promise<void>((resolve) => {
      child.once("exit", () => resolve());
      child.kill();
    });
    this.child = null;
  }

  async api<T = unknown>(method: string, p: string, body?: unknown): Promise<T> {
    const r = await fetch(`${this.info.admin}${p}`, {
      method,
      headers: {
        Authorization: `Bearer ${this.info.token}`,
        ...(body === undefined ? {} : { "Content-Type": "application/json" }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await r.text();
    if (!r.ok) throw new Error(`${method} ${p}: ${r.status} ${text}`);
    return (text ? JSON.parse(text) : undefined) as T;
  }

  async control<T = unknown>(p: string): Promise<T> {
    const r = await fetch(`${this.info.control}${p}`, { method: "POST" });
    const text = await r.text();
    if (!r.ok) throw new Error(`control ${p}: ${r.status} ${text}`);
    return JSON.parse(text) as T;
  }

  async boot(mac: string): Promise<string> {
    const r = await fetch(`${this.info.boot}/boot/v1/clients/${mac}.ipxe`);
    return r.text();
  }

  async agent<T = unknown>(token: string, p: string, body: unknown): Promise<T> {
    const r = await fetch(`${this.info.agents}${p}`, {
      method: "POST",
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    const text = await r.text();
    if (!r.ok) throw new Error(`agent ${p}: ${r.status} ${text}`);
    return JSON.parse(text) as T;
  }
}
