#!/usr/bin/env node
"use strict";

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const PLATFORM_PACKAGES = {
  "darwin-arm64": { pkg: "tdl-next-darwin-arm64", bin: "tdln" },
  "darwin-x64": { pkg: "tdl-next-darwin-x64", bin: "tdln" },
  "linux-x64": { pkg: "tdl-next-linux-x64-gnu", bin: "tdln" },
  "linux-arm64": { pkg: "tdl-next-linux-arm64-gnu", bin: "tdln" },
  "win32-x64": { pkg: "tdl-next-windows-x64", bin: "tdln.exe" },
};

function isRegularFile(candidate) {
  try {
    return fs.statSync(candidate).isFile();
  } catch {
    return false;
  }
}

// Returns the binary to run and whether it is this package's own platform binary.
function resolveBinaryPath() {
  const override = process.env.TDLN_BINARY_PATH;
  if (override && override.trim() !== "") {
    if (!isRegularFile(override)) {
      process.stderr.write(
        `error: TDLN_BINARY_PATH '${override}' does not point to an existing file.\n`,
      );
      process.exit(1);
    }
    // spawn searches PATH for a bare name, whereas statSync checked the current directory.
    const binPath = path.basename(override) === override ? path.resolve(override) : override;
    return { binPath, fromPackage: false };
  }

  const key = `${process.platform}-${process.arch}`;
  const target = PLATFORM_PACKAGES[key];
  if (!target) {
    process.stderr.write(
      `error: tdl-next does not publish a prebuilt npm binary for ${key}.\n` +
        `Build from source instead: cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked\n`,
    );
    process.exit(1);
  }

  try {
    const pkgJsonPath = require.resolve(`${target.pkg}/package.json`);
    const candidate = path.join(path.dirname(pkgJsonPath), "bin", target.bin);
    if (isRegularFile(candidate)) {
      return { binPath: candidate, fromPackage: true };
    }
  } catch {
    // Fall through to actionable error below.
  }

  process.stderr.write(
    `error: optional platform package '${target.pkg}' is not installed.\n` +
      `Ensure optional dependencies are enabled (do not pass --omit=optional) and reinstall 'tdl-next'.\n`,
  );
  process.exit(1);
}

const { binPath, fromPackage } = resolveBinaryPath();
// Preserve the selected manager even when the platform package is hoisted.
// The generic Node marker lets tdln infer the manager from the install path.
const requested = (process.env.TDLN_INSTALL_CHANNEL || "").trim().toLowerCase();
const manager = ["npm", "pnpm", "bun", "yarn"].includes(requested) ? requested : "node";
const env = fromPackage ? { ...process.env, TDLN_INSTALL_CHANNEL: manager } : process.env;
const child = spawn(binPath, process.argv.slice(2), {
  stdio: "inherit",
  windowsHide: true,
  env,
});

// Terminal Ctrl+C is delivered to the foreground process group; ignore SIGINT in this
// launcher on a TTY so tdln finishes restoring raw mode, alternate screen, WAL, and takeout
// leases. When non-interactive (e.g. `kill -INT <wrapper_pid>`), forward SIGINT to child.
for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(sig, () => {
    if (sig === "SIGINT" && process.stdin.isTTY) return;
    if (child.exitCode !== null || child.signalCode !== null) return;
    try {
      child.kill(sig);
    } catch {
      // The child exited while the signal was being delivered.
    }
  });
}

child.on("error", (err) => {
  process.stderr.write(`error: failed to launch '${binPath}': ${err.message}\n`);
  process.exit(1);
});

child.on("exit", (code, signal) => {
  if (signal) {
    const signalNumber = os.constants.signals[signal];
    process.exit(signalNumber ? 128 + signalNumber : 1);
  }
  process.exit(code ?? 1);
});
