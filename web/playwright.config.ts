import { defineConfig, devices } from "@playwright/test";

// The tests start their own diskora devserver (in-memory storage) per test
// file; see e2e/devserver.ts.
export default defineConfig({
  testDir: "e2e",
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 90_000,
  reporter: process.env.CI ? [["list"], ["html", { open: "never" }]] : "list",
  use: {
    ...devices["Desktop Chrome"],
    trace: "retain-on-failure",
  },
});
