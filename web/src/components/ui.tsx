import { useEffect, useId, useRef, useState } from "react";
import type { ReactNode } from "react";
import type { Role } from "../api";
import { useApp } from "../state";

export function Badge(props: { tone: "ok" | "warn" | "fail" | "info" | "muted"; children: ReactNode }) {
  return <span className={`badge badge-${props.tone}`}>{props.children}</span>;
}

export function stateTone(state: string): "ok" | "warn" | "fail" | "info" | "muted" {
  switch (state) {
    case "ok":
    case "ready":
    case "published":
    case "succeeded":
    case "enrolled":
    case "live":
      return "ok";
    case "warn":
    case "queued":
    case "running":
    case "delivered":
    case "provisioning":
    case "validated":
    case "discovered":
      return "info";
    case "fail":
    case "failed":
    case "unknown":
    case "unavailable":
      return "fail";
    case "expired":
    case "cancelled":
    case "retired":
    case "skip":
    case "disabled":
      return "muted";
    default:
      return "muted";
  }
}

/** A button shown only to roles allowed to use it; others see why not. */
export function Guarded(props: {
  need: Role;
  onClick: () => void;
  disabled?: boolean;
  danger?: boolean;
  children: ReactNode;
}) {
  const { allowed } = useApp();
  if (!allowed(props.need)) return null;
  return (
    <button
      type="button"
      className={props.danger ? "btn btn-danger" : "btn"}
      onClick={props.onClick}
      disabled={props.disabled}
    >
      {props.children}
    </button>
  );
}

/**
 * Modal confirmation for destructive actions. Lists what will be affected
 * and needs an explicit confirm; Escape or Cancel backs out.
 */
export function Confirm(props: {
  open: boolean;
  title: string;
  affected: string[];
  consequence: string;
  confirmLabel: string;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const titleId = useId();
  const descId = useId();
  useEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;
    if (props.open && !dialog.open) {
      if (typeof dialog.showModal === "function") dialog.showModal();
      else dialog.setAttribute("open", "");
      // The safe choice has focus, so a stray Enter backs out.
      cancelRef.current?.focus();
    } else if (!props.open && dialog.open) {
      if (typeof dialog.close === "function") dialog.close();
      else dialog.removeAttribute("open");
    }
  }, [props.open]);
  return (
    <dialog
      ref={ref}
      aria-labelledby={titleId}
      aria-describedby={descId}
      onCancel={(e) => {
        e.preventDefault();
        props.onCancel();
      }}
    >
      <h2 id={titleId}>{props.title}</h2>
      <div id={descId}>
        <p>{props.consequence}</p>
        <p>Affected:</p>
        <ul>
          {props.affected.map((a) => (
            <li key={a}>
              <code>{a}</code>
            </li>
          ))}
        </ul>
      </div>
      <div className="row">
        <button type="button" className="btn" onClick={props.onCancel} ref={cancelRef}>
          Cancel
        </button>
        <button type="button" className="btn btn-danger" onClick={props.onConfirm}>
          {props.confirmLabel}
        </button>
      </div>
    </dialog>
  );
}

/** Shows a secret once, with a copy button; it is never stored. */
export function SecretOnce(props: { label: string; value: string; onDone: () => void }) {
  const [copied, setCopied] = useState(false);
  const id = useId();
  return (
    <div className="panel secret" role="region" aria-labelledby={id}>
      <h3 id={id}>{props.label}</h3>
      <p>Shown once. Store it on the machine that needs it; Diskora keeps only a digest.</p>
      <input
        aria-label={props.label}
        className="mono"
        readOnly
        value={props.value}
        onFocus={(e) => e.currentTarget.select()}
      />
      <div className="row">
        <button
          type="button"
          className="btn"
          onClick={() => {
            void navigator.clipboard?.writeText(props.value).then(() => setCopied(true));
          }}
        >
          {copied ? "Copied" : "Copy"}
        </button>
        <button type="button" className="btn" onClick={props.onDone}>
          Done
        </button>
      </div>
    </div>
  );
}

export function Field(props: { label: string; children: (id: string) => ReactNode; hint?: string }) {
  const id = useId();
  const hintId = `${id}-hint`;
  return (
    <div className="field">
      <label htmlFor={id}>{props.label}</label>
      {props.children(id)}
      {props.hint && (
        <small id={hintId} className="hint">
          {props.hint}
        </small>
      )}
    </div>
  );
}

export function Loading(props: { what: string }) {
  return (
    <p className="muted" role="status">
      Loading {props.what}…
    </p>
  );
}

export function ErrorNote(props: { error: { message: string; code: string } | null }) {
  if (!props.error) return null;
  return (
    <p className="error" role="alert">
      {props.error.message} <code>{props.error.code}</code>
    </p>
  );
}

export function Empty(props: { children: ReactNode }) {
  return <p className="muted">{props.children}</p>;
}

export function bytes(n: number | null | undefined): string {
  if (n === null || n === undefined) return "unknown";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

export function when(iso: string | null | undefined): string {
  if (!iso) return "–";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}
