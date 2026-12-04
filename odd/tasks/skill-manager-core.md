# skill-manager-core — Rust Skill Manager: installed skills, updates, discovery
Objective: cross-platform egui desktop app that shows the skills installed on this PC, tells when an update is available and applies it, and searches/installs skills from skills.sh and other sources, advancing in small verified steps.
Branch: `feature/skill-manager-core` (from `master`) · Delivery strategy: `ask-on-risk` · Test runner: `cargo test --profile dev-lowmem -j 1` inside the harness (3 GB job-object cap), `cargo test` elsewhere · Engram mirror: unavailable in this session (no memory tools); this file is canonical.

## Specs

- **S1** The main window shows the skills installed on the user's PC. User, verbatim: "efectivamente necesito ver en esa pantallos los skills que yo tenga en mi pc". Roots are the ones Pi supports for global skills: `~/.pi/agent/skills` and `~/.agents/skills` (directories containing `SKILL.md`, discovered recursively).
- **S2** The app tells when an installed skill has an update and lets the user download it. User, verbatim: "otra cosa que quiero es poder saber cuando tienen una update y asi bajarla".
- **S3** From the same window the user can search for more skills and install them, e.g. from skills.sh or other sites. User, verbatim: "ademas me gustaria buscar desde esa misma venta mas skill e instalar por ejemplo en la web de skills.sh o en otras webs".
- **S4** Work advances little by little with an explicit check of where we are. User, verbatim: "para todos esto necesitamos hacer un check para saber donde estamos e ir avanzamndo poco a poco".
- **S5** One codebase for any OS. User, verbatim (L1): "podria ser para cualquier SO".

## Tasks

- **T0** · S5 · scaffold: egui/eframe 0.38 app shell, toolchain, README · inline · DONE (build, fmt, clippy clean) · commit: baseline on the feature branch (pending git identity).
- **T1** · S1 · installed-skills scanner (`src/skills.rs`, std-only, tested) wired into the window (sidebar by root with badges, search, detail, duplicate/invalid warnings, rescan) · writer (context backstop) · commit: work unit on the feature branch.
- **T2** · S2 · research: how installed skills record provenance (skills.sh / `npx skills add` lock file, git metadata) and how to detect a newer upstream version · explore · output: findings in `## Log`, refined S2.
- **T3** · S2 · update check + download in the app · route decided after T2 · commit: work unit.
- **T4** · S3 · research: skills.sh search API/CLI and other skill sources, install targets · explore · output: findings in `## Log`, refined S3.
- **T5** · S3 · search + install in the app · route decided after T4 · commit: work unit.
- **T6** · S5 · cross-platform verification (per-OS build in CI matrix or documented per-OS steps) · route TBD · commit: work unit.

## Log

- **L1** 2026-12-04, user verbatim: "Vamos a create un proyecto con rust el proyecto es de escritorio podria ser para cualquier SO es posible?"
- **L2** 2026-12-04, user verbatim: "Investiga en internet que se esta utilizando mas para hacer interfaces modernas" and "primero investiga". Research (crates.io 90-day downloads, GitHub stars, npm): Tauri 21,7 M / 113,5 K stars (most used), egui 11,9 M / 32,6 K, Dioxus 1,6 M / 40 K, Slint 1,4 M / 24,8 K, iced 1,0 M / 32,2 K. User chose egui ("egui (puro Rust)") and "Sí, instalalo con winget".
- **L3** 2026-12-04, user verbatim: "Necesito que revises los skills que tengo instalados global". Inventory: `C:\Users\furbox\.pi\agent\skills` 30 skills (29 `seo-*` + `docker-build-strategies`); `C:\Users\furbox\.agents\skills` 19 skills; all with valid frontmatter; `docker-build-strategies` duplicated byte-identical in both roots; 7 names (`chained-pr`, `cognitive-doc-design`, `judgment-day`, `skill-creator`, `skill-improver`, `skill-registry`, `work-unit-commits`) exist both in `.agents/skills` and in the gentle-pi package with diverging content. The harness runs with a sandboxed `HOME`/`USERPROFILE`, so these global skills are not loaded in this session.
- **L4** 2026-12-04, user verbatim: "Genial ya vi la app, efectivamente necesito ver en esa pantallos los skills que yo tenga en mi pc, otra cosa que quiero es poder saber cuando tienen una update y asi bajarla, ademas me gustaria buscar desde esa misma venta mas skill e instalar por ejemplo en la web de skills.sh o en otras webs para todos esto necesitamos hacer un check para saber donde estamos e ir avanzamndo poco a poco entiendes?" → S1–S4; feature document created with 7 tasks (T0 done, T1 next).
- **L5** 2026-12-04, user verbatim: "ya tenemos varias skill para que uses en este proyecto quizas alguna te sirva" → skills loaded for this feature: `C:\Users\furbox\.agents\skills\rust-best-practices\SKILL.md` (forwarded to every writer) and gentle-ai (ODD discipline).
- **Evidence (T0)**: `cargo build --profile dev-lowmem -j 1` OK → `target/dev-lowmem/rust-skill-manager.exe` (48,6 MB); app window "Rust Skill Manager" opened and closed by the user; `cargo fmt --check` clean; `cargo clippy --profile dev-lowmem -j 1` 0 warnings.
- **Environment (incident, resolved)**: harness sandboxes `HOME`/`USERPROFILE`/`APPDATA` (first rustup install landed in the sandbox; reinstalled to `C:\Users\furbox\.cargo` + `.rustup`, rustc 1.100.1 stable-msvc, PATH ok) and encloses every harness-launched process in a Windows job object with `JOB_OBJECT_LIMIT_JOB_MEMORY` = 3072 MB (confirmed via `QueryInformationJobObject`), so only `--profile dev-lowmem -j 1` compiles the egui dependency tree here; `MSVC Build Tools 17.14` installed via winget. Git identity is not configured in the sandboxed HOME; baseline commit pending the user's name/email.
