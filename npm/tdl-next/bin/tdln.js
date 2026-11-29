#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const PLATFORM_PACKAGES = {
  "darwin-arm64": { pkg: "tdl-next-darwin-arm64", bin: "tdln" },
  "darwin-x64": { pkg: "tdl-next-darwin-x64", bin: "tdln" },
  "linux-x64": { pkg: "tdl-next-linux-x64-gnu", bin: "tdln" },
  "linux-arm64": { pkg: "tdl-next-linux-arm64-gnu", bin: "tdln" },
  "win32-x64": { pkg: "tdl-next-windows-x64", bin: "tdln.exe" }
};

function resolveBinaryPath() {
  const override = process.env.TDLN_BINARY_PATH;
  if (override && fs.existsSync(override)) {
    return override;
  }

  const key = `${process.platform}-${process.arch}`;
  const target = PLATFORM_PACKAGES[key];
  if (!target) {
    process.stderr.write(
      `error: tdl-next does not publish a prebuilt npm binary for ${key}.\n` +
        `Build from source instead: cargo install --git https://github.com/beautifulrem/tdl-next.git tdl-cli --locked\n`
    );
    process.exit(1);
  }

  try {
    const pkgJsonPath = require.resolve(`${target.pkg}/package.json`);
    const candidate = path.join(path.dirname(pkgJsonPath), "bin", target.bin);
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  } catch (_) {
    // Fall through to actionable error below.
  }

  process.stderr.write(
    `error: optional platform package '${target.pkg}' is not installed.\n` +
      `Ensure optional dependencies are enabled (do not pass --omit=optional) and reinstall 'tdl-next'.\n`
  );
  process.exit(1);
}

const binPath = resolveBinaryPath();
const child = spawnSync(binPath, process.argv.slice(2), {
  stdio: "inherit",
  windowsHide: true
});

if (child.error) {
  process.stderr.write(`error: failed to launch '${binPath}': ${child.error.message}\n`);
  process.exit(1);
}

if (child.signal) {
  const sigMap = { SIGINT: 130, SIGTERM: 143 };
  process.exit(sigMap[child.signal] ?? 1);
}

process.exit(child.status ?? 1);
