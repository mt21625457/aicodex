import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";

import { afterEach, beforeEach } from "@jest/globals";

const homeVariables = ["AICODEX_HOME", "CODEX_HOME", "CODEX_SQLITE_HOME"] as const;
// The CLI also selects workload identity when a marker exists with an empty value.
const credentialVariables = [
  "OPENAI_API_KEY",
  "CODEX_API_KEY",
  "CODEX_ACCESS_TOKEN",
  "OPENAI_FEDERATION_RULE_ID",
  "OPENAI_IDENTITY_TOKEN_FILE",
  "OPENAI_IDENTITY_TOKEN_SOURCE",
  "OPENAI_SPIFFE_AUDIENCE",
  "OPENAI_SPIFFE_ID",
  "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
  "SPIFFE_ENDPOINT_SOCKET",
] as const;
const isolatedVariables = [...homeVariables, ...credentialVariables];
const originalEnv = new Map(isolatedVariables.map((key) => [key, process.env[key]]));
let currentCodexHome: string | undefined;

beforeEach(async () => {
  currentCodexHome = await fs.mkdtemp(path.join(os.tmpdir(), "codex-sdk-test-"));
  for (const key of homeVariables) {
    process.env[key] = currentCodexHome;
  }
  for (const key of credentialVariables) {
    delete process.env[key];
  }
});

afterEach(async () => {
  const codexHomeToDelete = currentCodexHome;
  currentCodexHome = undefined;

  for (const [key, value] of originalEnv) {
    if (value === undefined) {
      delete process.env[key];
    } else {
      process.env[key] = value;
    }
  }

  if (codexHomeToDelete) {
    await fs.rm(codexHomeToDelete, { recursive: true, force: true });
  }
});
