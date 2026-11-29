// Typed client for the Diskora admin API (/api/v1). The token is held in
// sessionStorage only and sent as a bearer header; it is never put in a URL.

export type Role = "viewer" | "operator" | "admin";
export type Writeback = "disposable" | "persistent" | "maintenance";
export type Profile = "linux-diagnostic" | "system-disk";

export interface Principal {
  name: string;
  role: Role;
  operator_id: string | null;
}

export interface Readiness {
  status: string;
  catalog: string;
  boot: string;
  storage: string;
  detail?: string;
}

export interface Client {
  id: string;
  mac: string;
  state: "discovered" | "enrolled";
  profile: Profile | null;
  image_id?: string;
  version_id?: string;
  writeback?: Writeback;
}

export interface Runtime {
  last_seen_at: string;
  peer: string;
  hostname: string;
  os: string;
  os_version: string;
  agent_version: string;
  uptime_seconds: number;
  system_disk: string | null;
}

export interface FleetEntry {
  client_id: string;
  mac: string;
  enrolled: boolean;
  agent_credential_issued_at: string | null;
  runtime: Runtime | null;
  online: boolean;
}

export type ActionKind = "reboot" | "shutdown" | "wake";

export interface Action {
  id: string;
  client_id: string;
  kind: ActionKind;
  state: string;
  requested_by: string;
  correlation_id: string;
  created_at: string;
  expires_at: string;
  delivered_at: string | null;
  finished_at: string | null;
  detail: string | null;
}

export interface Version {
  id: string;
  image_id: string;
  number: number;
  state: "draft" | "validated" | "published" | "retired";
  source_format: string;
  architecture: string;
  os_build: string | null;
  driver_profile: string | null;
  virtual_size: number | null;
  blake3: string | null;
  parent_version_id: string | null;
  note: string | null;
  created_at: string;
  published_at: string | null;
  retired_at: string | null;
  retired_reason: string | null;
}

export interface Publication {
  seq: number;
  version_id: string;
  previous_id: string | null;
  action: string;
  actor: string;
  at: string;
}

export interface ImageView {
  id: string;
  name: string;
  kind: "system" | "game";
  published_version_id: string | null;
  created_at: string;
  published_version: number | null;
  versions: Version[];
  publications: Publication[];
}

export interface Session {
  id: string;
  client_id: string;
  version_id: string;
  writeback: Writeback;
  state: string;
  boot_count?: number;
  created_at: string;
  updated_at?: string;
}

export interface SessionView {
  session: Session | null;
  logged_in?: string[];
}

export interface Snapshot {
  id: string;
  client_id: string;
  version_id: string;
  state: string;
  consistency: string;
  label: string | null;
  keep: boolean;
  created_at: string;
}

export interface Job {
  id: string;
  kind: string;
  state: "queued" | "running" | "succeeded" | "failed" | "cancelled";
  progress_done: number;
  progress_total: number;
  error_code: string | null;
  error_message: string | null;
  actor: string;
  correlation_id: string;
  resource: string;
  not_before?: string;
  created_at: string;
  finished_at: string | null;
}

export interface PoolStatus {
  volume_group: string;
  thin_pool: string;
  size_bytes: number;
  data_percent: number;
  metadata_percent: number;
}

export interface StorageStatus {
  pool: PoolStatus;
  max_data_percent: number;
  max_metadata_percent: number;
  admitting: boolean;
  portal: string;
}

export type CheckStatus = "skip" | "ok" | "warn" | "fail";

export interface Check {
  id: string;
  status: CheckStatus;
  summary: string;
  remedy?: string;
}

export interface DoctorReport {
  status: CheckStatus;
  version: string;
  checks: Check[];
}

export interface AuditEntry {
  seq: number;
  at: string;
  actor: string;
  action: string;
  resource: string;
  outcome: string;
  correlation_id: string;
  job_id: string | null;
  detail: string | null;
}

export interface Operator {
  id: string;
  name: string;
  role: Role;
  created_at: string;
  created_by: string;
  expires_at: string | null;
  revoked_at: string | null;
}

export interface AlertRecord {
  id: string;
  key: string;
  severity: "warn" | "fail";
  summary: string;
  remedy: string | null;
  opened_at: string;
  last_seen_at: string;
  resolved_at: string | null;
  acknowledged_at: string | null;
  acknowledged_by: string | null;
}

export interface BackupRecord {
  id: string;
  job_id: string | null;
  dir: string;
  prefix: string;
  created_at: string;
  catalog_sha256: string;
  versions: number;
  bytes: number;
}

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  constructor(status: number, code: string, message: string) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

const TOKEN_KEY = "diskora.token";
const SERVER_KEY = "diskora.server";

/** The server's base URL: same origin when served by diskora-server, or
 * the address configured in the desktop app. */
export function serverBase(): string {
  return (localStorage.getItem(SERVER_KEY) ?? "").replace(/\/+$/, "");
}

export function setServerBase(url: string): void {
  if (url) localStorage.setItem(SERVER_KEY, url);
  else localStorage.removeItem(SERVER_KEY);
}

export function storedToken(): string | null {
  return sessionStorage.getItem(TOKEN_KEY);
}

export function storeToken(token: string | null): void {
  if (token) sessionStorage.setItem(TOKEN_KEY, token);
  else sessionStorage.removeItem(TOKEN_KEY);
}

export const roleRank: Record<Role, number> = { viewer: 0, operator: 1, admin: 2 };

export function can(principal: Principal | null, needed: Role): boolean {
  return principal !== null && roleRank[principal.role] >= roleRank[needed];
}

type Method = "GET" | "POST" | "PUT" | "DELETE";

export async function request<T>(
  method: Method,
  path: string,
  body?: unknown,
  token: string | null = storedToken(),
): Promise<T> {
  const headers: Record<string, string> = { Accept: "application/json" };
  if (token) headers.Authorization = `Bearer ${token}`;
  if (body !== undefined) headers["Content-Type"] = "application/json";
  let response: Response;
  try {
    response = await fetch(`${serverBase()}${path}`, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      credentials: "omit",
      cache: "no-store",
    });
  } catch (err) {
    throw new ApiError(0, "unreachable", `Cannot reach the server: ${String(err)}`);
  }
  if (response.status === 204) return undefined as T;
  const text = await response.text();
  let json: unknown = undefined;
  try {
    json = text ? JSON.parse(text) : undefined;
  } catch {
    json = undefined;
  }
  if (!response.ok && response.status !== 503) {
    const error = (json as { error?: { code?: string; message?: string } } | undefined)?.error;
    throw new ApiError(
      response.status,
      error?.code ?? "http_" + response.status,
      error?.message ?? (text || response.statusText),
    );
  }
  return json as T;
}

export const api = {
  whoami: (token?: string) => request<Principal>("GET", "/api/v1/whoami", undefined, token),
  health: () => request<Readiness>("GET", "/api/v1/health"),
  clients: () => request<{ clients: Client[] }>("GET", "/api/v1/clients"),
  enroll: (id: string) => request<Client>("POST", `/api/v1/clients/${id}/enroll`),
  assign: (id: string, body: { profile: Profile; image?: string; writeback?: Writeback; version?: number }) =>
    request<Client>("PUT", `/api/v1/clients/${id}/assignment`, body),
  session: (id: string) => request<SessionView>("GET", `/api/v1/clients/${id}/session`),
  reset: (id: string) => request<Job>("POST", `/api/v1/clients/${id}/reset`),
  snapshots: (id: string) => request<{ snapshots: Snapshot[] }>("GET", `/api/v1/clients/${id}/snapshots`),
  snapshot: (id: string, label: string) =>
    request<Job>("POST", `/api/v1/clients/${id}/snapshots`, { label: label || undefined }),
  fleet: () => request<{ heartbeat_seconds: number; clients: FleetEntry[] }>("GET", "/api/v1/fleet"),
  actions: (id: string) => request<{ actions: Action[] }>("GET", `/api/v1/clients/${id}/actions`),
  act: (id: string, kind: ActionKind) => request<Action>("POST", `/api/v1/clients/${id}/actions`, { kind }),
  cancelAction: (id: string) => request<Action>("POST", `/api/v1/actions/${id}/cancel`),
  issueAgent: (id: string) =>
    request<{ client_id: string; token: string }>("POST", `/api/v1/clients/${id}/agent-credential`),
  revokeAgent: (id: string) => request<void>("DELETE", `/api/v1/clients/${id}/agent-credential`),
  images: () => request<{ images: ImageView[] }>("GET", "/api/v1/images"),
  createImage: (name: string, kind: "system" | "game") =>
    request<ImageView>("POST", "/api/v1/images", { name, kind }),
  importImage: (body: { image: string; path: string; format: string; os_build?: string; note?: string }) =>
    request<Job>("POST", "/api/v1/images/import", body),
  updateImage: (image: string, body: { path: string; note?: string }) =>
    request<Job>("POST", `/api/v1/images/${encodeURIComponent(image)}/update`, body),
  publish: (image: string, version: number) =>
    request<Job>("POST", `/api/v1/images/${encodeURIComponent(image)}/publish`, { version }),
  rollback: (image: string) => request<Job>("POST", `/api/v1/images/${encodeURIComponent(image)}/rollback`, {}),
  retire: (image: string, version: number) =>
    request<Job>("POST", `/api/v1/images/${encodeURIComponent(image)}/versions/${version}/retire`),
  storage: () => request<StorageStatus>("GET", "/api/v1/storage"),
  jobs: () => request<{ jobs: Job[] }>("GET", "/api/v1/jobs?limit=100"),
  job: (id: string) => request<Job>("GET", `/api/v1/jobs/${id}`),
  cancelJob: (id: string) => request<Job>("POST", `/api/v1/jobs/${id}/cancel`),
  doctor: () => request<DoctorReport>("GET", "/api/v1/doctor"),
  bundle: () => request<unknown>("GET", "/api/v1/doctor/bundle"),
  audit: () => request<{ entries: AuditEntry[] }>("GET", "/api/v1/audit?limit=200"),
  alerts: (all: boolean) => request<{ alerts: AlertRecord[] }>("GET", `/api/v1/alerts${all ? "?all=true" : ""}`),
  ackAlert: (id: string) => request<AlertRecord>("POST", `/api/v1/alerts/${id}/ack`),
  backups: () =>
    request<{ dir: string | null; max_age_hours: number | null; backups: BackupRecord[] }>("GET", "/api/v1/backups"),
  createBackup: () => request<Job>("POST", "/api/v1/backups"),
  operators: () => request<{ operators: Operator[] }>("GET", "/api/v1/operators"),
  createOperator: (name: string, role: Role, expires_at?: string) =>
    request<{ operator: Operator; token: string }>("POST", "/api/v1/operators", {
      name,
      role,
      expires_at: expires_at || undefined,
    }),
  rotateOperator: (id: string) =>
    request<{ operator: Operator; token: string }>("POST", `/api/v1/operators/${id}/rotate`, {}),
  revokeOperator: (id: string) => request<Operator>("POST", `/api/v1/operators/${id}/revoke`),
};
