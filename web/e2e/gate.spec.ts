// v0.6.0 gate, against the devserver (in-memory storage, loopback only):
// an operator provisions, boots, updates, diagnoses and resets a client
// through the dashboard; roles are enforced in the UI and by the server;
// pages pass an accessibility scan and work from the keyboard; the
// dashboard recovers after its event stream is cut.

import { test, expect } from "@playwright/test";
import type { Page } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";
import { DevServer } from "./devserver";

const MAC = "52:54:00:e2:e0:01";
const MAC2 = "52:54:00:e2:e0:02";

async function signIn(page: Page, dev: DevServer, token: string) {
  await page.goto(dev.info.ui);
  await page.getByLabel("Access token").fill(token);
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("heading", { level: 1, name: "Overview" })).toBeVisible();
  await expect(page.getByRole("status").filter({ hasText: "Live" })).toBeVisible();
}

function nav(page: Page, name: string) {
  return page.getByRole("navigation", { name: "Main" }).getByRole("link", { name, exact: true });
}

async function axe(page: Page, where: string) {
  const results = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
  const serious = results.violations.filter((v) => v.impact === "serious" || v.impact === "critical");
  expect(serious.map((v) => `${where}: ${v.id} ${v.help} (${v.nodes.map((n) => n.target.join(" ")).join(", ")})`)).toEqual([]);
}

async function operatorToken(dev: DevServer, name: string, role: string): Promise<string> {
  const r = await dev.api<{ token: string }>("POST", "/api/v1/operators", { name, role });
  return r.token;
}

test.describe("dashboard", () => {
  let dev: DevServer;

  test.beforeEach(async () => {
    dev = new DevServer();
    await dev.start();
  });

  test.afterEach(async () => {
    await dev.stop();
  });

  test("an operator provisions, boots, updates, diagnoses and resets a client", async ({ page }) => {
    const token = await operatorToken(dev, "otto", "operator");
    await dev.boot(MAC);
    await signIn(page, dev, token);
    await axe(page, "overview");
    // Operators can't manage accounts.
    await expect(nav(page, "Operators")).toHaveCount(0);

    // Provision: enroll.
    await nav(page, "Clients").click();
    await expect(page.getByRole("heading", { level: 1, name: "Clients" })).toBeVisible();
    await axe(page, "clients");
    await page.getByRole("button", { name: `Enroll ${MAC}` }).click();
    await expect(page.getByRole("row", { name: new RegExp(MAC) }).getByText("enrolled")).toBeVisible();

    // An image with a published version.
    await nav(page, "Images").click();
    await page.getByLabel("New image name").fill("win11");
    await page.getByRole("button", { name: "Create image" }).click();
    const panel = page.getByRole("region", { name: /win11/ });
    await expect(panel).toBeVisible();
    const v1 = await dev.control<{ path: string }>("/dev/source?name=v1.raw&fill=1");
    await panel.getByLabel("Source path on the server").fill(v1.path);
    await panel.getByLabel("OS build (optional)").fill("26100.1");
    await panel.getByRole("button", { name: "Start import" }).click();
    await panel.getByRole("button", { name: "Publish v1" }).click();
    await expect(panel.getByText("Published: version 1")).toBeVisible();
    await axe(page, "images");

    // Assign it as a persistent system disk.
    await nav(page, "Clients").click();
    await page.getByRole("link", { name: MAC }).click();
    await expect(page.getByRole("heading", { level: 1, name: new RegExp(MAC) })).toBeVisible();
    await page.getByLabel("Image").selectOption("win11");
    await page.getByLabel("Writeback", { exact: true }).selectOption("persistent");
    await page.getByRole("button", { name: "Assign" }).click();
    const enrollment = page.getByRole("region", { name: "Enrollment and profile" });
    await expect(enrollment.getByText("system-disk").first()).toBeVisible();

    // Boot: the client's firmware asks again and gets a sanboot script.
    const script = await dev.boot(MAC);
    expect(script).toContain("sanboot");
    await dev.control(`/dev/initiator/${MAC}/login`);
    const session = page.getByRole("region", { name: "Storage session" });
    await expect(session.getByText("win11 v1")).toBeVisible();
    await expect(session.getByText("ready")).toBeVisible();
    await axe(page, "client detail");

    // Update: publish v2 while the client runs; it keeps v1.
    const clients = await dev.api<{ clients: { id: string; mac: string }[] }>("GET", "/api/v1/clients");
    const id = clients.clients.find((c) => c.mac === MAC)!.id;
    await nav(page, "Images").click();
    const v2 = await dev.control<{ path: string }>("/dev/source?name=v2.raw&fill=2");
    await panel.getByLabel("Source path on the server").fill(v2.path);
    await panel.getByRole("button", { name: "Start import" }).click();
    await panel.getByRole("button", { name: "Publish v2" }).click();
    await expect(panel.getByText("Published: version 2")).toBeVisible();
    await page.goto(`${dev.info.ui}#/clients/${id}`);
    await expect(page.getByRole("heading", { level: 1, name: new RegExp(MAC) })).toBeVisible();
    await expect(session.getByText("win11 v1")).toBeVisible();

    // Diagnose: Doctor and a support bundle.
    await nav(page, "Doctor").click();
    await expect(page.getByText(/Overall:/)).toBeVisible();
    await expect(page.getByRole("list", { name: "Checks" }).getByText("storage.helper")).toBeVisible();
    const download = page.waitForEvent("download");
    await page.getByRole("button", { name: "Download support bundle" }).click();
    expect((await download).suggestedFilename()).toBe("diskora-doctor.json");
    await axe(page, "doctor");

    // Shut it down through its agent, then reset its storage.
    const agent = await dev.api<{ token: string }>("POST", `/api/v1/clients/${id}/agent-credential`);
    const report = { hostname: "pc-01", os: "windows", os_version: "10.0.26100", agent_version: "0.1.0", uptime_seconds: 60, system_disk: "iscsi" };
    await dev.agent(agent.token, "/agent/v1/heartbeat", report);
    await page.goto(`${dev.info.ui}#/clients/${id}`);
    const fleet = page.getByRole("region", { name: "Agent and fleet actions" });
    await expect(fleet.getByText("online")).toBeVisible();
    await fleet.getByRole("button", { name: "Shut down" }).click();
    const confirm = page.getByRole("dialog", { name: "Shut down this client?" });
    await expect(confirm.getByText("host pc-01")).toBeVisible();
    await confirm.getByRole("button", { name: "Shut down" }).click();
    await expect(fleet.getByRole("list", { name: "Recent actions" }).getByText("queued")).toBeVisible();
    const beat = await dev.agent<{ actions: { id: string; kind: string }[] }>(agent.token, "/agent/v1/heartbeat", report);
    expect(beat.actions.map((a) => a.kind)).toEqual(["shutdown"]);
    await dev.agent(agent.token, `/agent/v1/actions/${beat.actions[0]!.id}/result`, { outcome: "succeeded", detail: "shutdown scheduled" });
    await expect(fleet.getByRole("list", { name: "Recent actions" }).getByText("succeeded")).toBeVisible();
    await dev.control(`/dev/initiator/${MAC}/logout`);

    await session.getByRole("button", { name: "Reset client storage" }).click();
    const reset = page.getByRole("dialog", { name: "Reset this client's storage?" });
    await expect(reset.getByText(`client ${MAC}`)).toBeVisible();
    await expect(reset.getByText(/session .* \(win11 v1\)/)).toBeVisible();
    await axe(page, "reset dialog");
    await reset.getByRole("button", { name: "Reset" }).click();
    await expect(session.getByText("No live session")).toBeVisible();

    // The audit trail names the operator.
    await nav(page, "Audit").click();
    await expect(page.getByRole("row", { name: /otto.*client\.reset/ }).first()).toBeVisible();
    await axe(page, "audit");
  });

  test("a viewer sees no controls and the server refuses them anyway", async ({ page }) => {
    const token = await operatorToken(dev, "vera", "viewer");
    await dev.boot(MAC);
    await signIn(page, dev, token);
    await nav(page, "Clients").click();
    await expect(page.getByRole("link", { name: MAC })).toBeVisible();
    await expect(page.getByRole("button", { name: /Enroll/ })).toHaveCount(0);
    await page.getByRole("link", { name: MAC }).click();
    await expect(page.getByRole("button", { name: "Enroll" })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Wake" })).toHaveCount(0);
    await nav(page, "Doctor").click();
    await expect(page.getByRole("button", { name: "Download support bundle" })).toHaveCount(0);

    const clients = await dev.api<{ clients: { id: string }[] }>("GET", "/api/v1/clients");
    const refused = await page.evaluate(
      async ([url, t]) => (await fetch(url!, { method: "POST", headers: { Authorization: `Bearer ${t}` } })).status,
      [`${dev.info.admin}/api/v1/clients/${clients.clients[0]!.id}/enroll`, token],
    );
    expect(refused).toBe(403);
  });

  test("everything needed works from the keyboard", async ({ page }) => {
    await dev.boot(MAC);
    await page.goto(dev.info.ui);
    await page.keyboard.press("Tab");
    await expect(page.getByLabel("Access token")).toBeFocused();
    await page.keyboard.type(dev.info.token);
    await page.keyboard.press("Enter");
    const overview = page.getByRole("heading", { level: 1, name: "Overview" });
    await expect(overview).toBeFocused();

    // The skip link moves focus to the content.
    const skip = page.getByRole("link", { name: "Skip to content" });
    await skip.focus();
    await page.keyboard.press("Enter");
    await expect(page.locator("main")).toBeFocused();

    // Backwards from the content into the nav, then to Clients.
    const clientsLink = nav(page, "Clients");
    for (let i = 0; i < 20 && !(await clientsLink.evaluate((el) => el === document.activeElement)); i++) {
      await page.keyboard.press("Shift+Tab");
    }
    await expect(clientsLink).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(page.getByRole("heading", { level: 1, name: "Clients" })).toBeFocused();

    const enroll = page.getByRole("button", { name: `Enroll ${MAC}` });
    for (let i = 0; i < 30 && !(await enroll.evaluate((el) => el === document.activeElement)); i++) {
      await page.keyboard.press("Tab");
    }
    await expect(enroll).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(page.getByRole("row", { name: new RegExp(MAC) }).getByText("enrolled")).toBeVisible();

    // A destructive dialog opens with Cancel focused and closes on Escape
    // without doing anything.
    const clients = await dev.api<{ clients: { id: string }[] }>("GET", "/api/v1/clients");
    const id = clients.clients[0]!.id;
    await dev.api("POST", `/api/v1/clients/${id}/agent-credential`);
    await page.goto(`${dev.info.ui}#/clients/${id}`);
    const reboot = page.getByRole("button", { name: "Reboot" });
    await reboot.focus();
    await page.keyboard.press("Enter");
    const dialog = page.getByRole("dialog", { name: "Reboot this client?" });
    await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    const actions = await dev.api<{ actions: unknown[] }>("GET", `/api/v1/clients/${id}/actions`);
    expect(actions.actions).toEqual([]);
  });

  test("the dashboard recovers after its event stream is cut", async ({ page }) => {
    await dev.boot(MAC);
    await signIn(page, dev, dev.info.token);
    await nav(page, "Clients").click();
    await expect(page.getByRole("link", { name: MAC })).toBeVisible();

    // The server goes away: the dashboard says so and keeps the last data.
    await dev.stop();
    await expect(page.getByRole("alert").filter({ hasText: "Lost the live connection" })).toBeVisible({ timeout: 20_000 });
    await expect(page.getByRole("link", { name: MAC })).toBeVisible();

    // It comes back (a new process, so a new epoch), but the dashboard's
    // stream stays cut while the client is enrolled: no event can tell it.
    await page.route("**/api/v1/events", (route) => route.abort());
    await dev.start();
    const clients = await dev.api<{ clients: { id: string; mac: string }[] }>("GET", "/api/v1/clients");
    await dev.api("POST", `/api/v1/clients/${clients.clients.find((c) => c.mac === MAC)!.id}/enroll`);
    await page.waitForTimeout(1500);
    await expect(page.getByRole("row", { name: new RegExp(MAC) }).getByText("discovered")).toBeVisible();

    // Once it reconnects, the new epoch makes it reload what it missed,
    // and live changes flow again.
    await page.unroute("**/api/v1/events");
    await expect(page.getByRole("status").filter({ hasText: "Live" })).toBeVisible({ timeout: 30_000 });
    await expect(page.getByText("Lost the live connection")).toHaveCount(0);
    await expect(page.getByRole("row", { name: new RegExp(MAC) }).getByText("enrolled")).toBeVisible();
    await dev.boot(MAC2);
    await expect(page.getByRole("link", { name: MAC2 })).toBeVisible();
  });

  test("alerts and backups pages: an admin takes a backup", async ({ page }) => {
    await signIn(page, dev, dev.info.token);
    await nav(page, "Alerts").click();
    await expect(page.getByRole("heading", { level: 1, name: "Alerts" })).toBeVisible();
    await axe(page, "alerts");
    await nav(page, "Backups").click();
    await expect(page.getByText("No backups yet.")).toBeVisible();
    await axe(page, "backups");
    await page.getByRole("button", { name: "Create backup now" }).click();
    await expect(page.getByRole("row", { name: /diskora-\d{8}T\d{6}Z/ })).toBeVisible();
    // Doctor now sees a recent backup.
    await nav(page, "Doctor").click();
    await expect(page.getByRole("list", { name: "Checks" }).getByText(/newest backup is/)).toBeVisible();
  });
});
