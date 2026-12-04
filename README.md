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
Only UI state (search text, selected skill) is persisted; scan results, lock
joins and update statuses are rebuilt on every startup.

T3a-2 (S2, check only, per-skill on demand) done: on startup the app joins the
`~/.agents/.skill-lock.json` lock (v3) to installed skills by name — a name
present in several roots is tracked only for the `.agents/skills` copy, every
other copy shows `[--]` ("No tracked source"). There is no batch check:
GitHub's unauthenticated REST limit (60 requests/hour per IP, 2 per skill)
forbids checking every skill at once. The detail pane of a lock-tracked skill
(`source_type == "github"`) has a "Check for update" button that checks only
that skill on a background thread (one in-flight check per path; the button
reads "Checking..." and is disabled while it runs), marking the sidebar
`[ok]`/`[upd]`/`[err]`/`[chk]`. The last result is cached per skill path
with its age ("just now" / "checked <n> min ago") and is never re-checked
automatically on rescan, startup or selection — a new click re-checks
explicitly. Rescan drops the channel, the in-flight set and the cache, so a
stale worker can never overwrite fresh state. Rate-limit answers (HTTP 403/429)
report the `x-ratelimit-reset` time when the server sends it ("resets at
HH:MM UTC"), otherwise the plain retry message.
Downloading/applying an update (T3b) is implemented: when the cached status is
`UpdateAvailable`, the detail pane of a github-tracked skill shows a
"Download update…" button that opens a confirmation modal (repo,
current commit → new commit) with a danger-styled "Apply update" and
"Cancel". Apply runs on one worker thread per skill path (double clicks
are ignored) through download → hash → backup swap → lock rewrite → backup
removal, reporting `Applying` then `Applied { commit }` or
`Failed(reason)` without ever blocking the UI; after success the app
rescans so the detail shows the new commit and the status becomes
`UpToDate`. Safety: tar-slip entries (`..`, absolute paths) abort the
extraction, total output is capped at 100 MiB / 5000 entries, the previous
folder is kept as a sibling backup until the lock rewrite succeeds (and
restored on any later failure), and the lock file itself is rewritten
atomically (temp file + rename) with a one-time `.bak` copy, preserving
unknown keys and other entries.

T5 (S3 + S6) done: search + install. The top bar toggles the central panel
between "Installed" and "Discover" (the sidebar stays for Installed).
Discover searches skills.sh (`GET /api/search?q=`, name/source/installs plus
an `[installed]` marker by name), and selecting a hit resolves the skill
folder with the GitHub Trees API (shallowest exact `<skillId>/` match wins;
same-depth ties are offered as choices; `SKILL.md` at the repo root means a
repo-root skill) and previews the raw `SKILL.md` (frontmatter description
plus a ~2 KB head). "Install…" opens a confirmation modal (repo, skill
path, commit, destination) and installs on a worker thread: GitHub tarball
at the head commit → extract into `~/.agents/skills/<name>` (refuses when
the folder already exists) → folder hash → insert the lock entry through
the shared atomic lock writer (same mutex, `.bak`, unknown-key
preservation; `installedAt = updatedAt = now`, `pluginName` = skill id).
Files land first, lock second: a lock failure after the move keeps the
folder and reports `InstalledWithoutLock` (rescan hint; updates show
"untracked" until the entry is added). All network runs on worker threads
with progress states; rate-limit failures surface the reset message like
the update check. Rescan runs automatically after every install.

## Appearance

The app ships an "estudio oscuro" theme: graphite window/panel surfaces with a
desaturated steel-blue accent, roomier spacing, softly rounded windows and
menus, the Installed detail shown as a card, muted small-caps sidebar headers,
and a bottom status bar with live counts. It applies to the dark theme only —
picking Light in the top bar keeps the stock egui look, while Dark (or System
resolving to dark) gets the studio treatment.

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
src/lockfile.rs installed-skill provenance: `~/.agents/.skill-lock.json` (v3) model,
  join to installed skills by name (duplicates resolve to `.agents/skills`),
  atomic single-entry rewrite (`update_entry`, temp + rename, `.bak` copy)
  and millis-precision UTC timestamps, tested
src/skillhash.rs skill-folder content hash (SHA-256 over sorted `path/NUL/len/NUL/content`,
  CRLF-normalized, `metadata.json`/`.git`/`__pycache__`/`__pypackages` excluded), tested
src/apply.rs  update download + apply: GitHub tarball extraction limited to the skill
  folder (tar-slip rejection, size/entry caps), atomic backup swap with rollback,
  `apply_update` → lock update → backup removal pipeline, tested (no network)
src/updates.rs  update check (check only): lock commit vs GitHub default-branch head
  (`ureq`), per-skill `check_one` on a background thread, per-path result cache
  with age, rate-limit reset reporting, tested; no downloads
src/discover.rs search + resolve + preview: skills.sh search client (`parse_search_response`,
  URL-encoded query), pure `resolve_skill_path` over a GitHub Trees response
  (shallowest exact match, ties offered, repo-root skill, direct-path hint),
  `GithubRepo` tree/preview fetches reusing the check flow's resolver, tested (no network)
src/install.rs  install flow: tarball at head commit into `~/.agents/skills/<name>`
  (refuses existing folders, no backup needed), folder hash, lock insert via the
  shared writer; lock failure keeps the folder (`InstalledWithoutLock`), tested
  with an injected in-memory tarball (no network)
```

## Cross-platform builds

There is no cross-compilation setup in this repository: the supported approach is to build
on each OS (locally, or in CI with a per-OS build matrix, e.g. GitHub Actions on
`windows-latest` / `macos-latest` / `ubuntu-latest`). The same `cargo build --release` produces
a native binary on each platform; macOS builds require Apple's toolchain and cannot be done
from Windows or Linux.

Per-OS notes (documented, not yet exercised in this project):

- **Windows**: build as usual; the release binary is `target\release\rust-skill-manager.exe`
  and runs without a console thanks to `windows_subsystem`. For a real installer
  (Start-menu entry, uninstaller), the usual community tools are `cargo-wix`
  (MSI) or `cargo-pack`/`cargo-bundle` (NSIS/MSI).
- **macOS**: install the Xcode Command Line Tools, then `cargo build --release`.
  Distributing outside the App Store needs signing + notarization (`codesign`, `notarytool`)
  and a `.dmg`/`.app` bundle (e.g. via `cargo-bundle`); unsigned builds run after a
  Gatekeeper exception.
- **Linux**: install a C compiler plus the egui system dependencies
  (`libgtk-3-dev`, `libxkbcommon-dev` on Debian/Ubuntu, or the equivalent on other
  distros), then `cargo build --release`. Common distribution formats are `.deb`
  (e.g. via `cargo-deb`), `.rpm`, AppImage or Flatpak.
- **Memory**: the first build compiles ~450 dependency crates; on machines (or CI runners)
  with little free memory, lower parallelism with `cargo build -j N`, or use the
  `dev-lowmem` profile pattern documented above.
