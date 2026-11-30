import { workflow } from "@workflow/vitest";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [workflow()],
  test: { include: ["*.integration.test.ts", "observations.test.mjs"], testTimeout: 30_000 },
});
