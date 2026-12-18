// Copies LICENSE and NOTICE from the repository root into packages/wasm/ for
// `bun pm pack` and verifies that `pkg/dit.wasm` has already been built.
import { copyFileSync, existsSync, rmSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const PKG_ROOT = fileURLToPath(new URL("../", import.meta.url));
const DIT_ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const LEGAL_FILES = ["LICENSE", "NOTICE"] as const;

const mode = process.argv[2];

if (mode === "prepack") {
  const wasmPath = join(PKG_ROOT, "pkg", "dit.wasm");
  if (!existsSync(wasmPath)) {
    throw new Error(
      `Missing ${wasmPath}: run \`bun run build\` before packing @backshelf/dit-wasm`,
    );
  }
  for (const name of LEGAL_FILES) {
    copyFileSync(join(DIT_ROOT, name), join(PKG_ROOT, name));
  }
} else if (mode === "postpack") {
  for (const name of LEGAL_FILES) {
    rmSync(join(PKG_ROOT, name), { force: true });
  }
} else {
  throw new Error(`Expected "prepack" or "postpack", got ${String(mode)}`);
}
