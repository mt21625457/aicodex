import { fileURLToPath } from "node:url";

export function codexPathOverride() {
  const binaryName = process.platform === "win32" ? "aicodex.exe" : "aicodex";
  return (
    process.env.CODEX_EXECUTABLE ??
    fileURLToPath(new URL(`../../../codex-rs/target/debug/${binaryName}`, import.meta.url))
  );
}
