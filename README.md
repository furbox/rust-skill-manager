# Rust Skill Manager

Cross-platform desktop skill manager built with Rust and [egui](https://github.com/emilk/egui)
(via its native framework, `eframe`). One codebase, native binaries for Windows, macOS and Linux.

## Status

T1 (S1) done: the window shows the skills actually installed on this PC. On startup
(and on demand via the "Rescan" button) the app scans the Pi global-skill roots
(`~/.pi/agent/skills` and `~/.agents/skills`) for directories containing `SKILL.md`,
parses their frontmatter with std only, and groups them by root in the sidebar with a
search box. The detail pane shows name, description, root, paths, file count,
human-readable size, modified date, author/version when present, plus clear warnings
for invalid skills (with the reason) and duplicated names (with the other paths).
When nothing is found, the detail pane says so and lists the scanned roots.
Only UI state (search text, selected skill) is persisted; scan results are rebuilt
on every startup. Update checks/downloads (S2) and search/install (S3) are not
implemented yet.

## Requirements

- Rust toolchain via [rustup](https://rustup.rs) (stable).
- Windows: Visual Studio Build Tools with the "Desktop development with C++" workload
  (needed for the MSVC linker).
- macOS: Xcode Command Line Tools (`xcode-select --install`).
- Linux: a C compiler plus `libgtk-3-dev` and `libxkbcommon-dev` (Debian/Ubuntu package names).

## Run

```sh
cargo run               # debug build, opens the window
cargo run --release     # optimized build
RUST_LOG=debug cargo run
```

The first build compiles ~450 dependency crates; the heavy ones (`windows`, `wgpu-hal`, `naga`)
take a few minutes each. If `rustc` dies with `LLVM ERROR: out of memory`, the environment is
running out of committable memory while several `rustc` run in parallel. Lower parallelism with
`-j`, and in environments with a hard memory cap (CI runners, sandboxed shells that use a Windows
job object) use the low-memory profile:

```sh
cargo build --profile dev-lowmem -j 1   # dependencies at opt-level 0, no debuginfo; output in target/dev-lowmem/
cargo run --profile dev-lowmem
```

The executable lands in `target/release/rust-skill-manager` (`.exe` on Windows).

## Layout

```
src/main.rs   entry point: logger, window options, eframe::run_native
src/app.rs    SkillManagerApp: state, persistence, panels
src/skills.rs installed-skill scanner: frontmatter parser, scan, duplicates (std-only, tested)
```

## Cross-platform builds

There is no cross-compilation setup in this repository yet. The usual approach is to build on each
OS (locally or in CI with a per-OS build matrix); macOS builds require Apple's toolchain.
