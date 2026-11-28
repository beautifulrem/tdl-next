# tdl-next

An ultra-fast, pure-Rust Telegram transfer toolkit — CLI (`tdl` / `tdl-next`), authenticated HTTP range server, and fullscreen TUI.

## Usage

```sh
# Install globally
npm install -g tdl-next
tdl version
tdl tui

# Or run directly via npx / pnpm / bun
npx tdl-next doctor
```

This package resolves the precompiled native binary for your OS and CPU via `optionalDependencies` (`darwin-arm64`, `darwin-x64`, `linux-x64-gnu`, `linux-arm64-gnu`, `win32-x64-msvc`) with zero post-install scripts or compilation.

Full documentation: <https://github.com/beautifulrem/tdl-next>
