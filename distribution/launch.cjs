// Both desktop package formats launch this entry point with Node.js.
const { spawn } = require("node:child_process");
const path = require("node:path");

const targets = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-x64": "x86_64-unknown-linux-gnu",
  "win32-x64": "x86_64-pc-windows-msvc",
};
const target = targets[`${process.platform}-${process.arch}`];
if (!target) {
  console.error(`ReToken does not ship a binary for ${process.platform}/${process.arch}.`);
  process.exit(1);
}
const binary = process.platform === "win32" ? "retoken.exe" : "retoken";
const server = spawn(path.join(__dirname, "bin", target, binary), ["mcp"], { stdio: "inherit" });
server.on("error", (error) => {
  console.error(error.message);
  process.exitCode = 1;
});
server.on("exit", (code) => { process.exitCode = code ?? 1; });
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => server.kill(signal));
