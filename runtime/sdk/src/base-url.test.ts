import { afterEach, expect, it, vi } from "vitest";

afterEach(() => {
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
  vi.resetModules();
});

it.each([
  { label: "dev server talks to the local Core", url: "http://localhost:5173", prod: false, configured: "", expected: "http://localhost:9100" },
  { label: "bundle served by a local Core", url: "http://localhost:9187", prod: true, configured: "", expected: "http://localhost:9187" },
  { label: "bundle served by a remote Core", url: "https://staging.example.com", prod: true, configured: "", expected: "https://staging.example.com" },
  { label: "explicit Core URL wins", url: "https://app.example.com", prod: true, configured: "https://core.example.com", expected: "https://core.example.com" },
])("$label", async ({ url, prod, configured, expected }) => {
  const { hostname, origin } = new URL(url);
  vi.stubGlobal("window", { location: { hostname, origin } });
  vi.stubEnv("PROD", prod);
  vi.stubEnv("VITE_ROOTCX_URL", configured);
  const { DEFAULT_BASE_URL } = await import("./client");
  expect(DEFAULT_BASE_URL).toBe(expected);
});
