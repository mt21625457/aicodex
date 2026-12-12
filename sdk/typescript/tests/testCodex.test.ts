import { statSync } from "node:fs";
import path from "node:path";

import { beforeAll, expect, it } from "@jest/globals";

import { resolveTestRuntime } from "./testCodex";

beforeAll(() => {
  process.env.OPENAI_IDENTITY_TOKEN_SOURCE = "spiffe";
  process.env.OPENAI_SPIFFE_AUDIENCE = "";
  process.env.OPENAI_SPIFFE_ID = "fixture-id";
});

it("isolates both runtime homes, the state database, and provider credentials", () => {
  const home = process.env.CODEX_HOME;
  expect(home).toBeDefined();
  expect(process.env.AICODEX_HOME).toBe(home);
  expect(process.env.CODEX_SQLITE_HOME).toBe(home);
  expect(statSync(home!).isDirectory()).toBe(true);
  expect(process.env.OPENAI_API_KEY).toBeUndefined();
  expect(process.env.CODEX_API_KEY).toBeUndefined();
  expect(process.env.CODEX_ACCESS_TOKEN).toBeUndefined();
  expect(process.env.OPENAI_IDENTITY_TOKEN_SOURCE).toBeUndefined();
  expect(process.env.OPENAI_SPIFFE_AUDIENCE).toBeUndefined();
  expect(process.env.OPENAI_SPIFFE_ID).toBeUndefined();
});

it("rejects an empty explicit runtime override without falling back to an installed CLI", () => {
  expect(() => resolveTestRuntime("")).toThrow("CODEX_EXEC_PATH must not be empty");
});

it("requires an explicit runtime to point to an existing file", () => {
  const missing = path.join(process.env.CODEX_HOME!, "missing-aicodex");
  expect(() => resolveTestRuntime(missing)).toThrow("AICodex test runtime not found");
  expect(resolveTestRuntime(process.execPath)).toBe(process.execPath);
});
