import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { AppProvider } from "../state";
import { Confirm, Guarded } from "./ui";
import type { Principal } from "../api";
import { can } from "../api";

// The event stream needs fetch; give it one that never answers.
globalThis.fetch = vi.fn(() => new Promise<Response>(() => {})) as unknown as typeof fetch;

function as(role: Principal["role"], children: React.ReactNode) {
  return render(
    <AppProvider principal={{ name: "t", role, operator_id: null }} onSignOut={() => {}}>
      {children}
    </AppProvider>,
  );
}

describe("role gating", () => {
  it("orders roles", () => {
    const viewer: Principal = { name: "v", role: "viewer", operator_id: null };
    expect(can(viewer, "viewer")).toBe(true);
    expect(can(viewer, "operator")).toBe(false);
    expect(can({ ...viewer, role: "admin" }, "operator")).toBe(true);
    expect(can(null, "viewer")).toBe(false);
  });

  it("hides operator controls from viewers", () => {
    as("viewer", <Guarded need="operator" onClick={() => {}}>Reset</Guarded>);
    expect(screen.queryByRole("button", { name: "Reset" })).toBeNull();
  });

  it("shows them to operators", async () => {
    const click = vi.fn();
    as("operator", <Guarded need="operator" onClick={click}>Reset</Guarded>);
    await userEvent.click(screen.getByRole("button", { name: "Reset" }));
    expect(click).toHaveBeenCalledOnce();
  });
});

describe("Confirm", () => {
  it("lists what is affected and acts only on confirm", async () => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();
    render(
      <Confirm
        open
        title="Reset this client?"
        affected={["client 52:54:00:aa:00:01", "session abc"]}
        consequence="Writes are discarded."
        confirmLabel="Reset"
        onConfirm={onConfirm}
        onCancel={onCancel}
      />,
    );
    expect(screen.getByText("client 52:54:00:aa:00:01")).toBeInTheDocument();
    expect(screen.getByText("session abc")).toBeInTheDocument();
    // Cancel has focus first, so Enter does not destroy anything.
    expect(screen.getByRole("button", { name: "Cancel" })).toHaveFocus();
    await userEvent.keyboard("{Enter}");
    expect(onConfirm).not.toHaveBeenCalled();
    expect(onCancel).toHaveBeenCalledOnce();
    await userEvent.click(screen.getByRole("button", { name: "Reset" }));
    expect(onConfirm).toHaveBeenCalledOnce();
  });
});
