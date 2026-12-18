// Runs Rust format/clippy checks for the dit workspace followed by ESLint on
// this package. Any trailing CLI arguments (e.g. from turbo's `--max-warnings 0`)
// are ignored because ESLint is already invoked with `--max-warnings 0`.
const commands = [
  ["cargo", "fmt", "--manifest-path", "../../Cargo.toml", "--all", "--check"],
  [
    "cargo",
    "clippy",
    "--manifest-path",
    "../../Cargo.toml",
    "--workspace",
    "--all-targets",
    "--",
    "-D",
    "warnings",
  ],
  ["bun", "--bun", "eslint", ".", "--max-warnings", "0"],
];

for (const command of commands) {
  const { exitCode } = Bun.spawnSync(command, {
    stdio: ["inherit", "inherit", "inherit"],
  });
  if (exitCode !== 0) process.exit(exitCode);
}
