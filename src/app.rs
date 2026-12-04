//! Application state and UI for the skill manager.
//!
//! Shows the skills installed on this PC, grouped by scan root. The scan
//! itself lives in [`crate::skills`]; this module only keeps the UI state
//! (search text, selection) in persisted storage and rescans on startup.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use eframe::egui;

use crate::apply;
use crate::discover::{self, GithubRepo, SearchClient, SearchHit};
use crate::install::{self, InstallOutcome};
use crate::lockfile;
use crate::skills::{self, InstalledSkill, SkillRoot};
use crate::updates::{self, HeadResolver, UpdateStatus};

/// Which top-level view the central panel shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum View {
    /// The installed-skills list with its detail pane.
    #[default]
    Installed,
    /// The skills.sh search-and-install flow.
    Discover,
}

/// Pending move confirmation modal.
#[derive(Debug, Clone)]
struct MoveConfirm {
    /// Skill name (selection stays by name; it resolves to the new location).
    name: String,
    /// Current skill folder.
    src: PathBuf,
    /// Destination root the folder moves into.
    dest_root: PathBuf,
    /// Full destination folder (`dest_root` + folder name).
    dest: PathBuf,
    /// Tracking after the move, computed like `attach_lock`.
    will_be_tracked: bool,
}

/// Search state of the Discover view; results live in `discover_results`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum DiscoverSearch {
    /// Nothing searched yet (or the last search landed).
    #[default]
    Idle,
    /// A search worker is running.
    Searching,
    /// The last search failed; carries the reason.
    Failed(String),
}

/// A resolved skill ready to preview and install.
#[derive(Debug, Clone)]
struct DiscoverPreview {
    /// The search hit this preview was resolved from.
    hit: SearchHit,
    /// Frontmatter description, or `"…"` when unparseable.
    description: String,
    /// Raw `SKILL.md` head, truncated to ~2 KB.
    head: String,
    /// Skill folder inside the repo (`…/`, or empty for a repo-root skill).
    dir_prefix: String,
    /// Branch the tree and preview were fetched from.
    branch: String,
    /// Head commit the install would pin.
    head_commit: String,
}

/// Preview state of the selected Discover hit.
#[derive(Debug, Clone, Default)]
enum DiscoverPreviewState {
    /// Nothing selected yet.
    #[default]
    None,
    /// A resolve worker is running.
    Loading,
    /// Resolved and previewed.
    Ready(DiscoverPreview),
    /// Several same-depth folders matched: the user picks one.
    Ambiguous {
        /// The search hit the candidates were resolved from.
        hit: SearchHit,
        /// Branch the tree was fetched from.
        branch: String,
        /// Head commit the install would pin.
        head_commit: String,
        /// Tied dir prefixes for the user to choose from.
        candidates: Vec<String>,
    },
    /// The resolve or preview fetch failed; carries the reason.
    Failed(String),
}

/// Pending install confirmation modal.
#[derive(Debug, Clone)]
struct InstallConfirm {
    /// The search hit being installed.
    hit: SearchHit,
    /// Skill folder inside the repo (`…/`, or empty for a repo-root skill).
    dir_prefix: String,
    /// Head commit the install pins.
    head_commit: String,
    /// Destination folder (`~/.agents/skills/<name>`).
    dest: PathBuf,
}

/// Install worker outcome per search-hit id.
#[derive(Debug, Clone, Default)]
enum InstallState {
    /// No install ran for this hit yet.
    #[default]
    None,
    /// An install worker is running.
    Installing,
    /// Files installed and the lock entry added; carries the folder.
    Done(String),
    /// Files installed but the lock write failed; the folder stays put.
    /// `key` + `entry` are the retry payload for `lockfile::add_entry`.
    DoneWithoutLock {
        /// Skill folder now in place.
        folder: PathBuf,
        /// Why the lock entry is missing.
        reason: String,
        /// Lock key the entry would be stored under.
        key: String,
        /// Prepared lock entry for the retry (boxed: the other variants
        /// hold only a string or nothing, so an inline entry would balloon
        /// the enum).
        entry: Box<lockfile::NewLockEntry>,
    },
    /// The install failed; carries the reason.
    Failed(String),
}

/// Messages from Discover worker threads; polled every frame.
enum DiscoverMsg {
    /// A search finished.
    Searched(Result<Vec<SearchHit>, String>),
    /// A resolve (or candidate preview) finished for one hit id.
    Previewed(String, Result<PreviewOutcome, String>),
    /// An install finished for one hit id.
    Installed(String, Result<InstallOutcome, String>),
    /// A lock-write retry finished for one skill folder.
    LockRetried(PathBuf, Result<(), String>),
    /// A skill move finished for one source folder.
    SkillMoved(PathBuf, Result<PathBuf, String>),
}

/// Outcome of the select worker: ready to preview, or choices to offer.
enum PreviewOutcome {
    /// Resolved to one folder with its preview fetched.
    Ready(DiscoverPreview),
    /// Several same-depth folders matched; the user picks one.
    Ambiguous {
        /// The search hit the candidates were resolved from.
        hit: SearchHit,
        /// Branch the tree was fetched from.
        branch: String,
        /// Head commit the install would pin.
        head_commit: String,
        /// Tied dir prefixes for the user to choose from.
        candidates: Vec<String>,
    },
}

/// Derives Deserialize/Serialize so we can persist app state on shutdown.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(default)] // if we add new fields, give them default values when deserializing old state
pub struct SkillManagerApp {
    /// Text entered in the search box at the top of the sidebar.
    search: String,
    /// Name of the skill currently selected in the list, if any.
    selected: Option<String>,
    /// Fresh scan results; never persisted, rebuilt by [`SkillManagerApp::rescan`].
    #[serde(skip)]
    roots: Vec<SkillRoot>,
    /// Skill names found more than once; derived from `roots` on rescan.
    #[serde(skip)]
    duplicates: HashSet<String>,
    /// Latest update state per skill directory; never persisted.
    /// Keyed by path, not name: a duplicated name in two roots keeps one
    /// result per copy.
    #[serde(skip)]
    statuses: HashMap<PathBuf, UpdateStatus>,
    /// When each path's status was last obtained; never persisted. Absent
    /// means the skill was never checked in this session, so no re-check
    /// ever runs on its own (rescan, startup and selection stay silent).
    #[serde(skip)]
    checked_at: HashMap<PathBuf, Instant>,
    /// Paths with a worker thread currently running; one in-flight check
    /// per skill so repeated clicks never spawn a duplicate thread.
    #[serde(skip)]
    in_flight: HashSet<PathBuf>,
    /// Paths with an update-apply worker currently running; one apply in
    /// flight per skill so double clicks never spawn a duplicate thread.
    /// Checked separately from `in_flight` so a check and an apply could
    /// never share (or steal) each other's guard.
    #[serde(skip)]
    apply_in_flight: HashSet<PathBuf>,
    /// When the last rescan ran; shown in the status bar, never persisted.
    #[serde(skip)]
    last_rescan: Option<Instant>,
    /// Skill path awaiting apply confirmation in the modal dialog, if any.
    #[serde(skip)]
    confirm_update: Option<PathBuf>,
    /// Receives single-skill check results; polled every frame.
    #[serde(skip)]
    update_rx: Option<mpsc::Receiver<(PathBuf, UpdateStatus)>>,
    /// Shared sender cloned by each per-skill worker thread.
    #[serde(skip)]
    update_tx: Option<mpsc::Sender<(PathBuf, UpdateStatus)>>,
    /// Which top-level view the central panel shows; never persisted.
    #[serde(skip)]
    view: View,
    /// Text entered in the Discover search box; never persisted.
    #[serde(skip)]
    discover_query: String,
    /// Last search results; never persisted.
    #[serde(skip)]
    discover_results: Vec<SearchHit>,
    /// Search worker state; never persisted.
    #[serde(skip)]
    discover_search: DiscoverSearch,
    /// Id of the selected search hit, if any; never persisted.
    #[serde(skip)]
    discover_selected: Option<String>,
    /// Preview state of the selected hit; never persisted.
    #[serde(skip)]
    discover_preview: DiscoverPreviewState,
    /// Pending install confirmation modal, if any; never persisted.
    #[serde(skip)]
    install_confirm: Option<InstallConfirm>,
    /// Install outcome per search-hit id; never persisted.
    #[serde(skip)]
    install_states: HashMap<String, InstallState>,
    /// Receives Discover worker results; polled every frame.
    #[serde(skip)]
    discover_rx: Option<mpsc::Receiver<DiscoverMsg>>,
    /// Shared sender cloned by each Discover worker thread.
    #[serde(skip)]
    discover_tx: Option<mpsc::Sender<DiscoverMsg>>,
    /// Folders with a lock-retry worker currently running; one retry in
    /// flight per path so repeated clicks never spawn duplicate threads.
    #[serde(skip)]
    lock_retry_in_flight: HashSet<PathBuf>,
    /// Last lock-retry failure per skill folder; never persisted.
    #[serde(skip)]
    lock_retry_error: HashMap<PathBuf, String>,
    /// Folders with a move worker currently running; one move in flight
    /// per path so repeated clicks never spawn duplicate threads.
    #[serde(skip)]
    move_in_flight: HashSet<PathBuf>,
    /// Last move failure per source folder; never persisted.
    #[serde(skip)]
    move_error: HashMap<PathBuf, String>,
    /// Skill move awaiting confirmation in the modal dialog, if any.
    #[serde(skip)]
    move_confirm: Option<MoveConfirm>,
}

impl Default for SkillManagerApp {
    fn default() -> Self {
        let mut app = Self {
            search: String::new(),
            selected: None,
            roots: Vec::new(),
            duplicates: HashSet::new(),
            statuses: HashMap::new(),
            checked_at: HashMap::new(),
            in_flight: HashSet::new(),
            apply_in_flight: HashSet::new(),
            last_rescan: None,
            confirm_update: None,
            update_rx: None,
            update_tx: None,
            view: View::default(),
            discover_query: String::new(),
            discover_results: Vec::new(),
            discover_search: DiscoverSearch::default(),
            discover_selected: None,
            discover_preview: DiscoverPreviewState::default(),
            install_confirm: None,
            install_states: HashMap::new(),
            discover_rx: None,
            discover_tx: None,
            lock_retry_in_flight: HashSet::new(),
            lock_retry_error: HashMap::new(),
            move_in_flight: HashSet::new(),
            move_error: HashMap::new(),
            move_confirm: None,
        };
        // A synchronous scan stays simple and fast enough for ~50 skills.
        app.rescan();
        app
    }
}

impl SkillManagerApp {
    /// Called once before the first frame.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Load previous UI state (if any). Requires the `persistence` feature.
        // The scan itself is never restored: roots are always rescanned below.
        let mut app: Self = if let Some(storage) = cc.storage {
            eframe::get_value(storage, eframe::APP_KEY).unwrap_or_default()
        } else {
            Self::default()
        };
        app.rescan();
        apply_studio_theme(&cc.egui_ctx);
        log::debug!(
            "app started: {} skills, selected={:?}",
            app.roots
                .iter()
                .map(|root| root.skills.len())
                .sum::<usize>(),
            app.selected
        );
        app
    }

    /// Re-runs the scan and drops the selection when it no longer exists.
    fn rescan(&mut self) {
        self.last_rescan = Some(Instant::now());
        self.roots = skills::scan(&skills::default_roots());
        // The lock only records installs made through the skills CLI; a
        // missing or unreadable lock leaves every skill untracked.
        let lock = lockfile::lock_path().and_then(|path| match lockfile::load_skill_lock(&path) {
            // Only the observed v3 shape is joined; anything newer stays
            // untracked rather than misread.
            Ok(Some(lock)) if lock.version != 3 => {
                log::warn!(
                    "ignoring skill lock with unexpected version {} at {}",
                    lock.version,
                    path.display()
                );
                None
            }
            Ok(lock) => lock,
            Err(reason) => {
                log::warn!("ignoring skill lock: {reason}");
                None
            }
        });
        lockfile::attach_lock(&mut self.roots, lock.as_ref());
        self.duplicates = skills::duplicate_names(&self.roots);
        // A stale worker result must never overwrite fresh state: drop the
        // channel so late arrivals are lost, release every in-flight path
        // and clear the per-skill cache (review advisory R4-002).
        self.update_rx = None;
        self.update_tx = None;
        self.in_flight.clear();
        self.apply_in_flight.clear();
        self.checked_at.clear();
        // Previous results may name skills that no longer exist; tracked
        // skills restart from the explicit not-checked state.
        self.statuses.clear();
        for skill in self.roots.iter().flat_map(|root| root.skills.iter()) {
            if skill.tracked.is_some() {
                self.statuses
                    .insert(skill.path.clone(), UpdateStatus::NotChecked);
            }
        }
        let selected_gone = self.selected.as_deref().is_some_and(|name| {
            !self
                .roots
                .iter()
                .flat_map(|root| &root.skills)
                .any(|skill| skill.name == name)
        });
        if selected_gone {
            self.selected = None;
        }
    }

    /// Starts a background update check for one skill.
    ///
    /// Runs `check_one` on a worker thread so the UI stays responsive, then
    /// asks egui for a repaint when the result arrives over the channel.
    /// Does nothing when a check for that path is already running or the
    /// skill has no lock entry to compare against, so other skills stay
    /// untouched.
    fn start_single_check(&mut self, skill: &InstalledSkill, ctx: &egui::Context) {
        // `insert` returns false when the path is already present: one
        // in-flight check per skill, no duplicate threads.
        if skill.tracked.is_none() || !self.in_flight.insert(skill.path.clone()) {
            return;
        }
        // Lazily create the shared channel; each worker clones the sender.
        if self.update_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.update_tx = Some(tx);
            self.update_rx = Some(rx);
        }
        let Some(tx) = self.update_tx.clone() else {
            // Unreachable after the creation above; release the path if hit.
            self.in_flight.remove(&skill.path);
            return;
        };
        self.statuses
            .insert(skill.path.clone(), UpdateStatus::Checking);
        let skill = skill.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let resolver = updates::GitHubResolver::new();
            let status = updates::check_one(&skill, &resolver);
            let _ = tx.send((skill.path.clone(), status));
            ctx.request_repaint();
        });
    }

    /// Starts a background update download + apply for one skill.
    ///
    /// Runs `apply_update` → `update_entry` → `commit_backup_removal` on a
    /// worker thread so the UI never blocks, reporting `Applying` first and
    /// then `Applied` or `Failed` over the shared channel with a repaint.
    /// Does nothing when an apply for that path is already running, so a
    /// double click never spawns a duplicate thread.
    fn start_apply(&mut self, skill: &InstalledSkill, latest: &str, ctx: &egui::Context) {
        // `insert` returns false when the path is already present: one
        // in-flight apply per skill, no duplicate threads.
        if skill.tracked.is_none() || !self.apply_in_flight.insert(skill.path.clone()) {
            return;
        }
        // Lazily create the shared channel; each worker clones the sender.
        if self.update_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.update_tx = Some(tx);
            self.update_rx = Some(rx);
        }
        let Some(tx) = self.update_tx.clone() else {
            // Unreachable after the creation above; release the path if hit.
            self.apply_in_flight.remove(&skill.path);
            return;
        };
        self.statuses
            .insert(skill.path.clone(), UpdateStatus::Applying);
        let skill = skill.clone();
        let latest = latest.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let status = apply_one(&skill, &latest);
            let _ = tx.send((skill.path.clone(), status));
            ctx.request_repaint();
        });
    }

    /// Whether a skill name is already installed in any scanned root.
    ///
    /// Used for the `[installed]` marker in the Discover results list.
    fn is_installed(&self, name: &str) -> bool {
        self.roots
            .iter()
            .flat_map(|root| &root.skills)
            .any(|skill| skill.name == name)
    }

    /// Starts a skills.sh search on a worker thread.
    ///
    /// Runs `SearchClient::search` off the UI thread, then asks egui for a
    /// repaint when the results arrive over the Discover channel. Does
    /// nothing while a search is already running or the query is empty.
    fn start_search(&mut self, ctx: &egui::Context) {
        if matches!(self.discover_search, DiscoverSearch::Searching) {
            return;
        }
        let query = self.discover_query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        if self.discover_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.discover_tx = Some(tx);
            self.discover_rx = Some(rx);
        }
        let Some(tx) = self.discover_tx.clone() else {
            // Unreachable after the creation above.
            return;
        };
        self.discover_search = DiscoverSearch::Searching;
        self.discover_results.clear();
        self.discover_selected = None;
        self.discover_preview = DiscoverPreviewState::None;
        self.install_confirm = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = SearchClient::new().search(&query);
            let _ = tx.send(DiscoverMsg::Searched(result));
            ctx.request_repaint();
        });
    }

    /// Starts resolving one search hit on a worker thread.
    ///
    /// Runs default-branch → tree → resolve → preview off the UI thread so
    /// the interface never blocks on network I/O. Does nothing while a
    /// resolve is already running.
    fn start_preview(&mut self, hit: &SearchHit, ctx: &egui::Context) {
        if matches!(self.discover_preview, DiscoverPreviewState::Loading) {
            return;
        }
        if self.discover_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.discover_tx = Some(tx);
            self.discover_rx = Some(rx);
        }
        let Some(tx) = self.discover_tx.clone() else {
            // Unreachable after the creation above.
            return;
        };
        self.discover_selected = Some(hit.id.clone());
        self.discover_preview = DiscoverPreviewState::Loading;
        self.install_confirm = None;
        let hit = hit.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let outcome = resolve_preview(&hit);
            let _ = tx.send(DiscoverMsg::Previewed(hit.id.clone(), outcome));
            ctx.request_repaint();
        });
    }

    /// Starts fetching the preview for one user-chosen folder candidate.
    ///
    /// Same worker pattern as [`start_preview`][Self::start_preview]; the
    /// branch and head commit are already known, only the raw `SKILL.md`
    /// fetch runs here.
    fn start_candidate_preview(
        &mut self,
        hit: &SearchHit,
        branch: &str,
        head_commit: &str,
        dir_prefix: &str,
        ctx: &egui::Context,
    ) {
        if self.discover_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.discover_tx = Some(tx);
            self.discover_rx = Some(rx);
        }
        let Some(tx) = self.discover_tx.clone() else {
            // Unreachable after the creation above.
            return;
        };
        self.discover_preview = DiscoverPreviewState::Loading;
        self.install_confirm = None;
        let hit = hit.clone();
        let branch = branch.to_owned();
        let head_commit = head_commit.to_owned();
        let dir_prefix = dir_prefix.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let outcome = preview_candidate(&hit, &branch, &head_commit, &dir_prefix)
                .map(PreviewOutcome::Ready);
            let _ = tx.send(DiscoverMsg::Previewed(hit.id.clone(), outcome));
            ctx.request_repaint();
        });
    }

    /// Starts installing the confirmed skill on a worker thread.
    ///
    /// Runs `install_skill` off the UI thread, then asks egui for a repaint
    /// when the outcome arrives. The confirmation modal (repo, skill path,
    /// commit, destination) is the explicit user consent for this
    /// disk-and-lock write. Does nothing while this hit is installing.
    fn start_install(&mut self, confirm: &InstallConfirm, ctx: &egui::Context) {
        let id = confirm.hit.id.clone();
        if matches!(self.install_states.get(&id), Some(InstallState::Installing)) {
            return;
        }
        if self.discover_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.discover_tx = Some(tx);
            self.discover_rx = Some(rx);
        }
        let Some(tx) = self.discover_tx.clone() else {
            // Unreachable after the creation above.
            return;
        };
        let Some(dest_root) =
            crate::skills::home_dir().map(|home| home.join(".agents").join("skills"))
        else {
            self.install_states.insert(
                id,
                InstallState::Failed("cannot locate the home directory".to_owned()),
            );
            return;
        };
        let Some(lock_path) = crate::lockfile::lock_path() else {
            self.install_states.insert(
                id,
                InstallState::Failed("cannot locate the skill lock file".to_owned()),
            );
            return;
        };
        self.install_states
            .insert(id.clone(), InstallState::Installing);
        self.install_confirm = None;
        let confirm = confirm.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let outcome = install::install_skill(
                &confirm.hit,
                &confirm.dir_prefix,
                &confirm.head_commit,
                &dest_root,
                &lock_path,
            );
            let _ = tx.send(DiscoverMsg::Installed(id, outcome));
            ctx.request_repaint();
        });
    }

    /// Retries the lock write for a skill installed without its entry.
    ///
    /// Runs `lockfile::add_entry` with the carried `key` + `entry` on a
    /// worker thread so the UI never blocks, then asks egui for a repaint
    /// when the result arrives. Does nothing when a retry for that folder
    /// is already running: one retry in flight per path.
    fn start_lock_retry(
        &mut self,
        folder: &Path,
        key: &str,
        entry: &lockfile::NewLockEntry,
        ctx: &egui::Context,
    ) {
        // `insert` returns false when the path is already present: one
        // in-flight retry per skill, no duplicate threads.
        if !self.lock_retry_in_flight.insert(folder.to_path_buf()) {
            return;
        }
        if self.discover_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.discover_tx = Some(tx);
            self.discover_rx = Some(rx);
        }
        let Some(tx) = self.discover_tx.clone() else {
            // Unreachable after the creation above; release the path if hit.
            self.lock_retry_in_flight.remove(folder);
            return;
        };
        let Some(lock_path) = lockfile::lock_path() else {
            self.lock_retry_in_flight.remove(folder);
            self.lock_retry_error.insert(
                folder.to_path_buf(),
                "cannot locate the skill lock file".to_owned(),
            );
            return;
        };
        self.lock_retry_error.remove(folder);
        let folder = folder.to_path_buf();
        let key = key.to_owned();
        let entry = entry.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = lockfile::add_entry(&lock_path, &key, entry);
            let _ = tx.send(DiscoverMsg::LockRetried(folder, result));
            ctx.request_repaint();
        });
    }

    /// Moves a skill folder into another root on a worker thread.
    ///
    /// Runs `skills::move_skill_dir` off the UI thread, then asks egui for
    /// a repaint when the result arrives. The confirmation modal (source
    /// → destination plus the tracking consequence) is the explicit user
    /// consent for this rename. Does nothing when a move for that folder
    /// is already running: one move in flight per path.
    fn start_move(&mut self, confirm: &MoveConfirm, ctx: &egui::Context) {
        // `insert` returns false when the path is already present: one
        // in-flight move per skill, no duplicate threads.
        if !self.move_in_flight.insert(confirm.src.clone()) {
            return;
        }
        if self.discover_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.discover_tx = Some(tx);
            self.discover_rx = Some(rx);
        }
        let Some(tx) = self.discover_tx.clone() else {
            // Unreachable after the creation above; release the path if hit.
            self.move_in_flight.remove(&confirm.src);
            return;
        };
        self.move_error.remove(&confirm.src);
        let confirm = confirm.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = skills::move_skill_dir(&confirm.src, &confirm.dest_root);
            let _ = tx.send(DiscoverMsg::SkillMoved(confirm.src, result));
            ctx.request_repaint();
        });
    }

    /// Whether the lock holds an entry for `name` (the move consequence).
    ///
    /// Read from disk so the answer matches what `attach_lock` will join
    /// after the rescan; an unreadable or missing lock counts as no entry.
    fn lock_has_entry(name: &str) -> bool {
        lockfile::lock_path()
            .and_then(|path| lockfile::load_skill_lock(&path).ok().flatten())
            .is_some_and(|lock| lock.skills.contains_key(name))
    }

    /// Moves finished Discover results into state (polled each frame).
    ///
    /// Stale preview results (for a hit that is no longer selected) are
    /// ignored. A finished install rescans, so the new skill appears in the
    /// Installed view with its lock entry joined.
    fn poll_discover(&mut self) {
        let ready: Vec<DiscoverMsg> = {
            let Some(rx) = self.discover_rx.as_ref() else {
                return;
            };
            let mut ready = Vec::new();
            while let Ok(message) = rx.try_recv() {
                ready.push(message);
            }
            ready
        };
        let mut installed = false;
        for message in ready {
            match message {
                DiscoverMsg::Searched(result) => match result {
                    Ok(hits) => {
                        self.discover_results = hits;
                        self.discover_search = DiscoverSearch::Idle;
                    }
                    Err(reason) => {
                        self.discover_search = DiscoverSearch::Failed(reason);
                    }
                },
                DiscoverMsg::Previewed(id, result) => {
                    // The user may have selected another hit meanwhile.
                    if self.discover_selected.as_deref() != Some(id.as_str()) {
                        continue;
                    }
                    match result {
                        Ok(PreviewOutcome::Ready(preview)) => {
                            self.discover_preview = DiscoverPreviewState::Ready(preview);
                        }
                        Ok(PreviewOutcome::Ambiguous {
                            hit,
                            branch,
                            head_commit,
                            candidates,
                        }) => {
                            self.discover_preview = DiscoverPreviewState::Ambiguous {
                                hit,
                                branch,
                                head_commit,
                                candidates,
                            };
                        }
                        Err(reason) => {
                            self.discover_preview = DiscoverPreviewState::Failed(reason);
                        }
                    }
                }
                DiscoverMsg::Installed(id, result) => match result {
                    Ok(InstallOutcome::Installed { folder }) => {
                        self.install_states
                            .insert(id, InstallState::Done(folder.display().to_string()));
                        installed = true;
                    }
                    Ok(InstallOutcome::InstalledWithoutLock {
                        folder,
                        reason,
                        key,
                        entry,
                    }) => {
                        self.install_states.insert(
                            id,
                            InstallState::DoneWithoutLock {
                                folder,
                                reason,
                                key,
                                entry,
                            },
                        );
                        installed = true;
                    }
                    Err(reason) => {
                        self.install_states.insert(id, InstallState::Failed(reason));
                    }
                },
                DiscoverMsg::LockRetried(folder, result) => {
                    self.lock_retry_in_flight.remove(&folder);
                    match result {
                        Ok(()) => {
                            // The lock now holds the carried entry: rescan so
                            // the skill joins as tracked, and mark the
                            // install done so the retry button goes away.
                            self.lock_retry_error.remove(&folder);
                            let done = InstallState::Done(folder.display().to_string());
                            for state in self.install_states.values_mut() {
                                if matches!(state, InstallState::DoneWithoutLock { folder: f, .. } if *f == folder)
                                {
                                    *state = done.clone();
                                }
                            }
                            self.rescan();
                        }
                        Err(reason) => {
                            self.lock_retry_error.insert(folder, reason);
                        }
                    }
                }
                DiscoverMsg::SkillMoved(src, result) => match result {
                    Ok(_dest) => {
                        // Selection stays by name, so it resolves to the new
                        // location on its own; rescan to show it there.
                        self.move_in_flight.remove(&src);
                        self.move_error.remove(&src);
                        self.move_confirm = None;
                        self.rescan();
                    }
                    Err(reason) => {
                        self.move_in_flight.remove(&src);
                        self.move_error.insert(src, reason);
                        self.move_confirm = None;
                    }
                },
            }
        }
        if installed {
            self.rescan();
        }
    }

    /// Moves finished single-skill results into `statuses` (polled each frame).
    ///
    /// Results for paths no longer in the scan are ignored, so a late
    /// worker can never overwrite fresh state.
    fn poll_update_results(&mut self) {
        // Drain first so the borrow of the channel ends before the rescan
        // below needs `&mut self` (an `Applied` result rescans).
        let ready: Vec<(PathBuf, UpdateStatus)> = {
            let Some(rx) = self.update_rx.as_ref() else {
                return;
            };
            // Drain every ready result; each worker sends exactly one message.
            let mut ready = Vec::new();
            while let Ok(message) = rx.try_recv() {
                ready.push(message);
            }
            ready
        };
        let mut applied_path: Option<PathBuf> = None;
        for (path, status) in ready {
            self.in_flight.remove(&path);
            self.apply_in_flight.remove(&path);
            let known = self
                .roots
                .iter()
                .flat_map(|root| &root.skills)
                .any(|skill| skill.path == path);
            if !known {
                continue;
            }
            if matches!(status, UpdateStatus::Applied { .. }) {
                applied_path = Some(path.clone());
            }
            self.statuses.insert(path.clone(), status);
            self.checked_at.insert(path, Instant::now());
        }
        // After a successful apply the lock holds the new commit and the
        // folder on disk is the new one: rescan so the detail shows the
        // new commit, then mark the path up to date (new lock commit ==
        // the applied head, so no re-check is needed).
        if let Some(path) = applied_path {
            self.confirm_update = None;
            self.rescan();
            if self
                .roots
                .iter()
                .flat_map(|root| &root.skills)
                .any(|skill| skill.path == path)
            {
                self.statuses.insert(path.clone(), UpdateStatus::UpToDate);
                self.checked_at.insert(path, Instant::now());
            }
        }
    }

    /// Human age of a path's cached result: "just now" under a minute,
    /// otherwise "checked <n> min ago". `None` means never checked.
    fn checked_age(&self, path: &Path) -> Option<String> {
        let when = self.checked_at.get(path)?;
        let secs = when.elapsed().as_secs();
        if secs < 60 {
            Some("just now".to_owned())
        } else {
            Some(format!("checked {} min ago", secs / 60))
        }
    }

    /// ASCII marker for the skill's update state (`[ok]`/`[upd]`/`[err]`/
    /// `[chk]`), or `[--]` for untracked skills with no known source.
    /// `None` means tracked but not checked yet: no marker.
    fn status_marker(&self, skill: &InstalledSkill) -> Option<&'static str> {
        if skill.tracked.is_none() {
            return Some("[--]");
        }
        match self.statuses.get(&skill.path) {
            Some(UpdateStatus::UpToDate) => Some("[ok]"),
            Some(UpdateStatus::UpdateAvailable { .. }) => Some("[upd]"),
            Some(UpdateStatus::Applying) => Some("[chk]"),
            Some(UpdateStatus::Applied { .. }) => Some("[ok]"),
            Some(UpdateStatus::Failed(_)) => Some("[err]"),
            Some(UpdateStatus::Checking) => Some("[chk]"),
            // Untracked is covered by the early return above; kept for exhaustiveness.
            Some(UpdateStatus::Untracked) => Some("[--]"),
            Some(UpdateStatus::NotChecked) | None => None,
        }
    }

    /// One-line description of the skill's update state for the detail pane.
    fn status_line(&self, skill: &InstalledSkill) -> String {
        match self.statuses.get(&skill.path) {
            Some(UpdateStatus::UpToDate) => "up to date".to_owned(),
            Some(UpdateStatus::UpdateAvailable { latest_commit }) => {
                format!("update available (latest {})", short_sha(latest_commit))
            }
            Some(UpdateStatus::Failed(reason)) => format!("failed: {reason}"),
            Some(UpdateStatus::Checking) => "checking...".to_owned(),
            Some(UpdateStatus::Applying) => "applying update...".to_owned(),
            Some(UpdateStatus::Applied { commit }) => {
                format!("update applied ({})", short_sha(commit))
            }
            // Untracked skills show the static "No tracked source" line instead.
            Some(UpdateStatus::Untracked) => "no tracked source".to_owned(),
            Some(UpdateStatus::NotChecked) | None => "not checked yet".to_owned(),
        }
    }

    /// Total number of discovered skills across all roots.
    fn total_skills(&self) -> usize {
        self.roots.iter().map(|root| root.skills.len()).sum()
    }

    /// Counts for the status bar: (installed, pending updates, untracked, invalid).
    fn status_counts(&self) -> (usize, usize, usize, usize) {
        let mut pending = 0;
        let mut untracked = 0;
        let mut invalid = 0;
        for skill in self.roots.iter().flat_map(|root| &root.skills) {
            if matches!(
                self.statuses.get(&skill.path),
                Some(UpdateStatus::UpdateAvailable { .. })
            ) {
                pending += 1;
            }
            if skill.tracked.is_none() {
                untracked += 1;
            }
            if !skill.valid {
                invalid += 1;
            }
        }
        (self.total_skills(), pending, untracked, invalid)
    }

    /// Human age of the last rescan for the status bar.
    fn rescan_age(&self) -> String {
        match self.last_rescan {
            None => "never".to_owned(),
            Some(when) => {
                let secs = when.elapsed().as_secs();
                if secs < 60 {
                    "just now".to_owned()
                } else {
                    format!("{} min ago", secs / 60)
                }
            }
        }
    }

    /// Bottom status bar: one-line live summary plus the last-rescan age.
    fn status_bar(&self, ui: &mut egui::Ui) {
        let (installed, pending, untracked, invalid) = self.status_counts();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{installed} installed · {pending} update(s) pending · {untracked} untracked · {invalid} invalid"
                ))
                .small()
                .weak(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!("last rescan: {}", self.rescan_age()))
                        .small()
                        .weak(),
                );
            });
        });
    }

    /// Whether a skill matches the current search box (case-insensitive).
    fn matches_query(skill: &InstalledSkill, query: &str) -> bool {
        query.is_empty()
            || skill.name.to_lowercase().contains(query)
            || skill.description.to_lowercase().contains(query)
    }

    /// Every selected-name match across roots, in sidebar order.
    fn selected_matches(&self) -> Vec<&InstalledSkill> {
        let Some(name) = self.selected.as_deref() else {
            return Vec::new();
        };
        self.roots
            .iter()
            .flat_map(|root| &root.skills)
            .filter(|skill| skill.name == name)
            .collect()
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        // The top panel is often a good place for a menu bar:
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Quit").clicked() {
                    ui.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });

            if ui.button("Rescan").clicked() {
                self.rescan();
            }

            ui.separator();
            ui.selectable_value(&mut self.view, View::Installed, "Installed");
            ui.selectable_value(&mut self.view, View::Discover, "Discover");

            egui::widgets::global_theme_preference_buttons(ui);
        });
    }

    /// Sidebar label for a skill: stable ASCII markers so no font glyphs are
    /// required (`[!]` invalid, `[dup]` duplicated name, `[ok]`/`[upd]`/
    /// `[err]`/`[chk]` update state, `[--]` untracked), colored by severity
    /// so broken skills stand out in red and pending updates in gold.
    fn sidebar_text(&self, skill: &InstalledSkill) -> egui::RichText {
        let mut label = String::new();
        if !skill.valid {
            label.push_str("[!] ");
        }
        if let Some(marker) = self.status_marker(skill) {
            label.push_str(marker);
            label.push(' ');
        }
        label.push_str(&skill.name);
        if self.duplicates.contains(&skill.name) {
            label.push_str(" [dup]");
        }
        let text = egui::RichText::new(label);
        let failed = matches!(
            self.statuses.get(&skill.path),
            Some(UpdateStatus::Failed(_))
        );
        let needs_update = matches!(
            self.statuses.get(&skill.path),
            Some(UpdateStatus::UpdateAvailable { .. })
        );
        if !skill.valid || failed {
            text.color(STUDIO_ERROR)
        } else if needs_update || self.duplicates.contains(&skill.name) {
            text.color(STUDIO_WARN)
        } else {
            text
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.heading("Skills");
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .hint_text("Search…")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        ui.label(egui::RichText::new(format!("{} installed", self.total_skills())).weak());
        ui.add_space(4.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Collect the click first so we don't mutate `self` while iterating it.
            let mut clicked: Option<String> = None;
            let query = self.search.trim().to_lowercase();
            for root in &self.roots {
                // Collapsible section per install root; egui persists the
                // open/closed state across runs by header id.
                let updates = root
                    .skills
                    .iter()
                    .filter(|skill| {
                        matches!(
                            self.statuses.get(&skill.path),
                            Some(UpdateStatus::UpdateAvailable { .. })
                        )
                    })
                    .count();
                let mut header = format!("{} ({})", root.label, root.skills.len());
                if updates > 0 {
                    header.push_str(&format!(" · {updates} update(s)"));
                }
                if !root.present {
                    header.push_str(" (not present)");
                }
                ui.add_space(4.0);
                // Muted small-caps-style header (size/weight only, no custom
                // fonts); the id salt keeps the open state persisted by egui.
                egui::CollapsingHeader::new(egui::RichText::new(header).small().weak())
                    .id_salt(format!("root:{}", root.path.display()))
                    .default_open(true)
                    .show(ui, |ui| {
                        if !root.present {
                            return;
                        }
                        let mut shown = 0;
                        for skill in &root.skills {
                            if !Self::matches_query(skill, &query) {
                                continue;
                            }
                            shown += 1;
                            let is_selected = self.selected.as_deref() == Some(skill.name.as_str());
                            if ui
                                .selectable_label(is_selected, self.sidebar_text(skill))
                                .clicked()
                            {
                                clicked = Some(skill.name.clone());
                            }
                        }
                        if shown == 0 {
                            ui.label(egui::RichText::new("no matches").weak());
                        }
                    });
            }
            if let Some(name) = clicked {
                self.selected = Some(name);
            }
        });
    }

    fn detail_pane(&mut self, ui: &mut egui::Ui) {
        if self.total_skills() == 0 {
            ui.heading("No skills found");
            ui.add_space(6.0);
            ui.label("No skills were found on this PC. Scanned roots:");
            for root in &self.roots {
                ui.label(format!("- {} ({})", root.label, root.path.display()));
            }
            if self.roots.is_empty() {
                ui.label("- (no scan roots configured)");
            }
            return;
        }

        // Clone the selection so the per-skill check below can borrow
        // `self` mutably while rendering from the owned copy.
        let Some(skill) = self
            .selected_matches()
            .first()
            .map(|selected| (*selected).clone())
        else {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new("Select a skill from the sidebar").weak());
            });
            return;
        };
        let other_copies: Vec<PathBuf> = self
            .roots
            .iter()
            .flat_map(|root| &root.skills)
            .filter(|other| other.name == skill.name && other.path != skill.path)
            .map(|other| other.path.clone())
            .collect();
        let is_duplicate = self.duplicates.contains(&skill.name);

        ui.heading(&skill.name);
        if !skill.valid {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!(
                    "Invalid skill: {}",
                    skill.invalid_reason.as_deref().unwrap_or("unknown reason")
                ))
                .color(STUDIO_ERROR)
                .strong(),
            );
        }
        if is_duplicate {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Duplicate name: this skill exists in more than one place.")
                    .color(STUDIO_WARN)
                    .strong(),
            );
            for other in &other_copies {
                ui.label(format!("- also at {}", other.display()));
            }
        }
        ui.add_space(6.0);
        ui.label(&skill.description);
        ui.add_space(8.0);
        ui.separator();

        egui::Grid::new("skill-detail")
            .num_columns(2)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                ui.label("Root:");
                ui.label(format!(
                    "{} ({})",
                    skill.root_label,
                    skill.root_path.display()
                ));
                ui.end_row();
                ui.label("Skill path:");
                ui.label(skill.path.display().to_string());
                ui.end_row();
                ui.label("Files:");
                ui.label(format!("{}", skill.file_count));
                ui.end_row();
                ui.label("Size:");
                ui.label(skills::format_bytes(skill.total_bytes));
                ui.end_row();
                ui.label("Modified:");
                ui.label(skills::format_system_time(skill.modified));
                ui.end_row();
                if let Some(author) = skill.author.as_deref() {
                    ui.label("Author:");
                    ui.label(author);
                    ui.end_row();
                }
                if let Some(version) = skill.version.as_deref() {
                    ui.label("Version:");
                    ui.label(version);
                    ui.end_row();
                }
            });
        ui.add_space(8.0);
        ui.separator();
        ui.strong("Source");
        match skill.tracked.as_ref() {
            None => {
                ui.label("No tracked source (not installed through the skills CLI lock)");
            }
            Some(entry) => {
                egui::Grid::new("skill-source")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Repo:");
                        ui.label(&entry.source);
                        ui.end_row();
                        ui.label("Installed commit:");
                        ui.label(short_sha(&entry.commit));
                        ui.end_row();
                        ui.label("Installed:");
                        ui.label(&entry.installed_at);
                        ui.end_row();
                        ui.label("Status:");
                        // The cached result keeps its age so the user sees
                        // how fresh it is; a new click re-checks explicitly.
                        let mut status = self.status_line(&skill);
                        if let Some(age) = self.checked_age(&skill.path) {
                            status.push_str(&format!(" ({age})"));
                        }
                        ui.label(status);
                        ui.end_row();
                    });
                // Per-skill, on-demand check: one skill costs 2 GitHub
                // calls, so a batch over every skill would burn the
                // unauthenticated rate limit (L12). Only github sources
                // can be checked here.
                if entry.source_type == "github" {
                    ui.add_space(4.0);
                    let checking = self.in_flight.contains(&skill.path);
                    let applying = self.apply_in_flight.contains(&skill.path);
                    // ASCII dots match the "checking..." status line and
                    // avoid glyphs the UI font may lack.
                    let label = if checking {
                        "Checking..."
                    } else {
                        "Check for update"
                    };
                    // Disabled while this skill's check runs; other skills
                    // stay clickable.
                    if ui
                        .add_enabled(!checking && !applying, egui::Button::new(label))
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.start_single_check(&skill, &ctx);
                    }
                    // The download button appears only for the cached
                    // `UpdateAvailable` state: applying anything else (a
                    // fresh check, an in-flight apply) has no known head.
                    if let Some(UpdateStatus::UpdateAvailable { latest_commit }) =
                        self.statuses.get(&skill.path)
                    {
                        let latest = latest_commit.clone();
                        ui.add_space(4.0);
                        if ui
                            .add_enabled(
                                !checking && !applying,
                                egui::Button::new("Download update…"),
                            )
                            .clicked()
                        {
                            self.confirm_update = Some(skill.path.clone());
                        }
                        // Modal confirmation: repo plus current → new commit,
                        // with a danger-styled apply and a cancel.
                        if self.confirm_update.as_ref() == Some(&skill.path) {
                            let mut close = false;
                            let mut apply = false;
                            egui::Window::new(format!("Update {}", skill.name))
                                .collapsible(false)
                                .resizable(false)
                                .show(ui.ctx(), |ui| {
                                    ui.label(format!("Repo: {}", entry.source));
                                    ui.label(format!(
                                        "Commit: {} → {}",
                                        short_sha(&entry.commit),
                                        short_sha(&latest)
                                    ));
                                    ui.add_space(4.0);
                                    ui.label(
                                        "This replaces the installed skill folder \nwith the new commit (the previous folder \nis kept as a backup until the lock update succeeds).",
                                    );
                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new("Apply update")
                                                        .color(egui::Color32::WHITE),
                                                )
                                                .fill(egui::Color32::DARK_RED),
                                            )
                                            .clicked()
                                        {
                                            apply = true;
                                        }
                                        if ui.button("Cancel").clicked() {
                                            close = true;
                                        }
                                    });
                                });
                            if apply {
                                close = true;
                                let ctx = ui.ctx().clone();
                                self.start_apply(&skill, &latest, &ctx);
                            }
                            if close {
                                self.confirm_update = None;
                            }
                        }
                    }
                }
            }
        }
        self.retry_section(ui, &skill);
        self.move_section(ui, &skill);
        self.move_modal(ui);
    }

    /// "Retry lock write" for a skill installed without its lock entry.
    ///
    /// Shown in the detail pane when the last install result for the
    /// selected skill is `InstalledWithoutLock` (matched by folder, which
    /// survives the post-install rescan). The worker retries
    /// `lockfile::add_entry` with the carried data; success rescans so the
    /// skill joins as tracked, failure shows a `Failed`-style message.
    fn retry_section(&mut self, ui: &mut egui::Ui, skill: &InstalledSkill) {
        // The install ran in the Discover view keyed by hit id; the folder
        // is the join key that survives the rescan into this pane.
        let pending = self
            .install_states
            .values()
            .filter_map(|state| match state {
                InstallState::DoneWithoutLock {
                    folder,
                    reason,
                    key,
                    entry,
                } if *folder == skill.path => Some((reason.clone(), key.clone(), entry.clone())),
                _ => None,
            })
            .next();
        let Some((reason, key, entry)) = pending else {
            return;
        };
        // A retried entry already joined by `attach_lock` hides this
        // section; the install state flips to `Done` on success anyway.
        if skill.tracked.is_some() {
            return;
        }
        ui.add_space(8.0);
        ui.separator();
        ui.strong("Lock entry missing");
        ui.label(&reason);
        if let Some(failed) = self.lock_retry_error.get(&skill.path) {
            ui.label(egui::RichText::new(format!("retry failed: {failed}")).color(STUDIO_ERROR));
        }
        let retrying = self.lock_retry_in_flight.contains(&skill.path);
        let label = if retrying {
            "Retrying…"
        } else {
            "Retry lock write"
        };
        if ui
            .add_enabled(!retrying, egui::Button::new(label))
            .clicked()
        {
            let ctx = ui.ctx().clone();
            self.start_lock_retry(&skill.path, &key, &entry, &ctx);
        }
    }

    /// "Move to…" an installed skill between configured roots.
    ///
    /// One button per other root (only when 2+ roots are configured);
    /// clicking opens the confirmation modal. The button is disabled while
    /// the skill has any in-flight check, apply, lock retry or move, plus
    /// while any install runs (installs land new folders, so moving then
    /// would race the rescan).
    fn move_section(&mut self, ui: &mut egui::Ui, skill: &InstalledSkill) {
        if self.roots.len() < 2 {
            return;
        }
        let destinations: Vec<(String, PathBuf)> = self
            .roots
            .iter()
            .filter(|root| root.path != skill.root_path && root.present)
            .map(|root| (root.label.clone(), root.path.clone()))
            .collect();
        if destinations.is_empty() {
            return;
        }
        ui.add_space(8.0);
        ui.separator();
        ui.strong("Location");
        ui.label(format!("Current root: {}", skill.root_label));
        if let Some(failed) = self.move_error.get(&skill.path) {
            ui.label(egui::RichText::new(format!("move failed: {failed}")).color(STUDIO_ERROR));
        }
        let busy = self.in_flight.contains(&skill.path)
            || self.apply_in_flight.contains(&skill.path)
            || self.lock_retry_in_flight.contains(&skill.path)
            || self.move_in_flight.contains(&skill.path)
            || self
                .install_states
                .values()
                .any(|state| matches!(state, InstallState::Installing));
        if self.move_in_flight.contains(&skill.path) {
            ui.label("Moving…");
            return;
        }
        for (label, dest_root) in destinations {
            if ui
                .add_enabled(!busy, egui::Button::new(format!("Move to {label}…")))
                .clicked()
            {
                let name = skill.name.clone();
                let file_name = skill.path.file_name().unwrap_or_default().to_owned();
                let dest = dest_root.join(file_name);
                // Same consequence `attach_lock` computes: entries are
                // name-keyed, so moving into the lock target root tracks
                // the skill exactly when an entry exists for the name.
                let will_be_tracked =
                    lockfile::is_agents_skills_root(&dest_root) && Self::lock_has_entry(&name);
                self.move_confirm = Some(MoveConfirm {
                    name,
                    src: skill.path.clone(),
                    dest_root,
                    dest,
                    will_be_tracked,
                });
            }
        }
    }

    /// Move confirmation modal: source → destination plus the tracking
    /// consequence. Opening it and clicking Move is the explicit user
    /// consent for the rename.
    fn move_modal(&mut self, ui: &mut egui::Ui) {
        let Some(confirm) = self.move_confirm.clone() else {
            return;
        };
        let mut close = false;
        let mut apply = false;
        egui::Window::new(format!("Move {}", confirm.name))
            .collapsible(false)
            .resizable(false)
            .show(ui.ctx(), |ui| {
                ui.label(format!("From: {}", confirm.src.display()));
                ui.label(format!("To: {}", confirm.dest.display()));
                ui.add_space(4.0);
                if confirm.will_be_tracked {
                    ui.label("This skill will be tracked (a lock entry exists for this name).");
                } else {
                    ui.label("This skill will be untracked (no lock entry). Updates will show \"untracked\" until an entry is added.");
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("Move").color(egui::Color32::WHITE))
                                .fill(egui::Color32::DARK_RED),
                        )
                        .clicked()
                    {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if apply {
            close = true;
            let ctx = ui.ctx().clone();
            self.start_move(&confirm, &ctx);
        }
        if close {
            self.move_confirm = None;
        }
    }

    /// Discover view: search box, results, preview and install confirmation.
    ///
    /// Replaces the detail pane while the sidebar stays for Installed; every
    /// network step runs on worker threads with progress states, so the UI
    /// never blocks.
    fn discover_pane(&mut self, ui: &mut egui::Ui) {
        ui.heading("Discover skills");
        ui.add_space(4.0);
        ui.label("Search skills.sh, preview the SKILL.md, then install into ~/.agents/skills.");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let searching = matches!(self.discover_search, DiscoverSearch::Searching);
            let response = ui.add_enabled(
                !searching,
                egui::TextEdit::singleline(&mut self.discover_query)
                    .desired_width(f32::INFINITY)
                    .hint_text("Search skills…"),
            );
            // Enter in the search box counts as clicking Search.
            let go = ui
                .add_enabled(
                    !searching,
                    egui::Button::new(if searching { "Searching…" } else { "Search" }),
                )
                .clicked()
                || (response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)));
            if go {
                let ctx = ui.ctx().clone();
                self.start_search(&ctx);
            }
        });
        if let DiscoverSearch::Failed(reason) = &self.discover_search {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(reason).color(egui::Color32::RED));
        }
        ui.add_space(4.0);

        // Collect-then-act: the columns borrow `self` immutably while
        // rendering, and the worker starts need `&mut self` afterwards.
        let mut pick: Option<SearchHit> = None;
        let mut candidate_pick: Option<(SearchHit, String, String, String)> = None;
        let mut install_click: Option<DiscoverPreview> = None;
        ui.columns(2, |cols| {
            cols[0].vertical(|ui| {
                ui.strong(format!("Results ({})", self.discover_results.len()));
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if self.discover_results.is_empty()
                        && matches!(self.discover_search, DiscoverSearch::Idle)
                    {
                        ui.label(egui::RichText::new("No results yet — run a search.").weak());
                    }
                    for hit in &self.discover_results {
                        let mut label = format!("{} — {}", hit.name, hit.source);
                        if self.is_installed(&hit.name) {
                            label.push_str(" [installed]");
                        }
                        label.push_str(&format!(" ({} installs)", hit.installs));
                        let selected = self.discover_selected.as_deref() == Some(hit.id.as_str());
                        if ui.selectable_label(selected, label).clicked() {
                            pick = Some(hit.clone());
                        }
                    }
                });
            });
            cols[1].vertical(|ui| {
                ui.strong("Preview");
                match &self.discover_preview {
                    DiscoverPreviewState::None => {
                        ui.label(egui::RichText::new("Select a result to preview.").weak());
                    }
                    DiscoverPreviewState::Loading => {
                        ui.label("Loading preview…");
                    }
                    DiscoverPreviewState::Failed(reason) => {
                        ui.label(egui::RichText::new(reason).color(egui::Color32::RED));
                    }
                    DiscoverPreviewState::Ready(preview) => {
                        Self::render_preview(ui, preview);
                        let installing = matches!(
                            self.install_states.get(&preview.hit.id),
                            Some(InstallState::Installing)
                        );
                        if ui
                            .add_enabled(!installing, egui::Button::new("Install…"))
                            .clicked()
                        {
                            install_click = Some(preview.clone());
                        }
                        Self::render_install_state(ui, self.install_states.get(&preview.hit.id));
                    }
                    DiscoverPreviewState::Ambiguous {
                        hit,
                        branch,
                        head_commit,
                        candidates,
                    } => {
                        ui.label("Several folders match this skill — pick one:");
                        for candidate in candidates {
                            if ui.button(format!("{candidate}SKILL.md")).clicked() {
                                candidate_pick = Some((
                                    hit.clone(),
                                    branch.clone(),
                                    head_commit.clone(),
                                    candidate.clone(),
                                ));
                            }
                        }
                    }
                }
            });
        });

        if let Some(hit) = pick {
            let ctx = ui.ctx().clone();
            self.start_preview(&hit, &ctx);
        }
        if let Some((hit, branch, head_commit, dir_prefix)) = candidate_pick {
            let ctx = ui.ctx().clone();
            self.start_candidate_preview(&hit, &branch, &head_commit, &dir_prefix, &ctx);
        }
        if let Some(preview) = install_click {
            let dest = crate::skills::home_dir().and_then(|home| {
                install::install_dir_name(&preview.dir_prefix, &preview.hit.skill_id)
                    .ok()
                    .map(|dir_name| home.join(".agents").join("skills").join(dir_name))
            });
            match dest {
                Some(dest) => {
                    self.install_confirm = Some(InstallConfirm {
                        hit: preview.hit.clone(),
                        dir_prefix: preview.dir_prefix.clone(),
                        head_commit: preview.head_commit.clone(),
                        dest,
                    });
                }
                None => {
                    self.install_states.insert(
                        preview.hit.id.clone(),
                        InstallState::Failed("cannot locate the home directory".to_owned()),
                    );
                }
            }
        }
        self.install_modal(ui);
    }

    /// Renders one resolved preview: description, folder path and head.
    fn render_preview(ui: &mut egui::Ui, preview: &DiscoverPreview) {
        ui.label(egui::RichText::new(&preview.hit.name).strong());
        ui.label(format!(
            "{} — {} installs",
            preview.hit.source, preview.hit.installs
        ));
        ui.add_space(4.0);
        ui.label(&preview.description);
        ui.add_space(4.0);
        if preview.dir_prefix.is_empty() {
            ui.label("Folder: SKILL.md at the repo root");
        } else {
            ui.label(format!("Folder: {}SKILL.md", preview.dir_prefix));
        }
        ui.label(format!("Branch: {}", preview.branch));
        ui.label(format!("Commit: {}", short_sha(&preview.head_commit)));
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .max_height(300.0)
            .show(ui, |ui| {
                ui.monospace(&preview.head);
            });
        ui.add_space(4.0);
    }

    /// Renders the install outcome for one hit, if any.
    fn render_install_state(ui: &mut egui::Ui, state: Option<&InstallState>) {
        match state {
            None | Some(InstallState::None) => {}
            Some(InstallState::Installing) => {
                ui.label("Installing…");
            }
            Some(InstallState::Done(folder)) => {
                ui.label(
                    egui::RichText::new(format!("Installed to {folder}"))
                        .color(egui::Color32::GREEN),
                );
            }
            Some(InstallState::DoneWithoutLock { folder, reason, .. }) => {
                ui.label(
                    egui::RichText::new(format!("Installed to {} but: {reason}", folder.display()))
                        .color(egui::Color32::YELLOW),
                );
            }
            Some(InstallState::Failed(reason)) => {
                ui.label(egui::RichText::new(reason).color(egui::Color32::RED));
            }
        }
    }

    /// Install confirmation modal: repo, skill path, commit, destination.
    ///
    /// Opening this modal and clicking Install is the explicit user consent
    /// for the disk-and-lock write.
    fn install_modal(&mut self, ui: &mut egui::Ui) {
        let Some(confirm) = self.install_confirm.clone() else {
            return;
        };
        let mut close = false;
        let mut apply = false;
        egui::Window::new(format!("Install {}", confirm.hit.name))
            .collapsible(false)
            .resizable(false)
            .show(ui.ctx(), |ui| {
                ui.label(format!("Repo: {}", confirm.hit.source));
                ui.label(format!("Skill path: {}SKILL.md", confirm.dir_prefix));
                ui.label(format!("Commit: {}", short_sha(&confirm.head_commit)));
                ui.label(format!("Destination: {}", confirm.dest.display()));
                ui.add_space(4.0);
                ui.label(
                    "The skill folder is downloaded at this commit and moved into ~/.agents/skills, \nthen the lock entry is added. The install refuses when the destination folder \nalready exists.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Install").color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::DARK_RED),
                        )
                        .clicked()
                    {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if apply {
            close = true;
            let ctx = ui.ctx().clone();
            self.start_install(&confirm, &ctx);
        }
        if close {
            self.install_confirm = None;
        }
    }
}

/// Runs the full T3b apply pipeline for one skill on a worker thread.
///
/// `apply_update` (download + backup swap) → `update_entry` (lock rewrite)
/// → `commit_backup_removal`. A lock-update failure rolls the previous
/// folder back; every failure names whether a rollback happened.
fn apply_one(skill: &InstalledSkill, latest: &str) -> UpdateStatus {
    let Some(entry) = skill.tracked.as_ref() else {
        return UpdateStatus::Failed("no tracked source for this skill".to_owned());
    };
    let Some(lock_path) = lockfile::lock_path() else {
        return UpdateStatus::Failed("cannot locate the skill lock file".to_owned());
    };
    let outcome = match apply::apply_update(entry, latest, &skill.path) {
        Ok(outcome) => outcome,
        Err(reason) => return UpdateStatus::Failed(reason),
    };
    let now = lockfile::now_iso8601_utc_millis();
    if let Err(reason) =
        lockfile::update_entry(&lock_path, &skill.name, latest, &outcome.folder_hash, &now)
    {
        // The folder was swapped but the lock still names the old commit:
        // restore the previous folder so disk and lock agree again.
        return match apply::rollback(&outcome.backup_path, &skill.path) {
            Ok(()) => UpdateStatus::Failed(format!(
                "could not update lock: {reason}; rolled back to the previous folder"
            )),
            Err(rollback_reason) => UpdateStatus::Failed(format!(
                "could not update lock: {reason}; ROLLBACK FAILED: {rollback_reason}"
            )),
        };
    }
    if let Err(reason) = apply::commit_backup_removal(&outcome.backup_path) {
        log::warn!(
            "update of `{}` applied but backup {} was left behind: {reason}",
            skill.name,
            outcome.backup_path.display()
        );
    }
    UpdateStatus::Applied {
        commit: latest.to_owned(),
    }
}

/// Resolves one search hit to a preview on a worker thread.
///
/// Default branch → skill tree → [`discover::resolve_skill_path`] → raw
/// `SKILL.md` preview; a same-depth tie returns the candidates for the
/// user to choose from instead of an error.
fn resolve_preview(hit: &SearchHit) -> Result<PreviewOutcome, String> {
    let repo = GithubRepo::new();
    let branch = repo.default_branch(&hit.source)?;
    let tree = repo.skill_tree(&hit.source, &branch)?;
    let head_commit = crate::updates::GitHubResolver::new().head_commit(&hit.source)?;
    match discover::resolve_candidates(&tree, &hit.skill_id)? {
        discover::ResolveOutcome::Single(dir_prefix) => {
            preview_candidate(hit, &branch, &head_commit, &dir_prefix).map(PreviewOutcome::Ready)
        }
        discover::ResolveOutcome::Ambiguous(candidates) => Ok(PreviewOutcome::Ambiguous {
            hit: hit.clone(),
            branch,
            head_commit,
            candidates,
        }),
    }
}

/// Fetches the `SKILL.md` preview for one already-resolved folder.
fn preview_candidate(
    hit: &SearchHit,
    branch: &str,
    head_commit: &str,
    dir_prefix: &str,
) -> Result<DiscoverPreview, String> {
    let repo = GithubRepo::new();
    let (description, head) = repo.fetch_skill_preview(&hit.source, branch, dir_prefix)?;
    Ok(DiscoverPreview {
        hit: hit.clone(),
        description,
        head,
        dir_prefix: dir_prefix.to_owned(),
        branch: branch.to_owned(),
        head_commit: head_commit.to_owned(),
    })
}

/// Muted status tones for the estudio oscuro palette: a softened red for
/// broken skills and a muted amber for pending updates/duplicates, so the
/// sidebar markers sit well on graphite instead of glaring pure-bright.
const STUDIO_ERROR: egui::Color32 = egui::Color32::from_rgb(224, 108, 92);
const STUDIO_WARN: egui::Color32 = egui::Color32::from_rgb(217, 164, 65);

/// "Estudio oscuro": a dark editor-like theme (think Zed/VS Code).
///
/// Tunes `Visuals::dark()` field by field — never built from scratch — and
/// installs it as the *dark* style only (`style_mut_of(Theme::Dark)`), so
/// the top-bar theme toggle keeps working: Light stays stock egui, while
/// Dark (or a System preference that resolves to dark) gets the studio
/// treatment. Called once from [`SkillManagerApp::new`]; switching themes
/// afterwards just flips between the stock light style and this one.
fn apply_studio_theme(ctx: &egui::Context) {
    // Graphite surfaces with a desaturated steel-blue accent (#6E9BB8),
    // quieted to a dark slate (#355870) where it fills selections and
    // pressed widgets.
    const WINDOW_FILL: egui::Color32 = egui::Color32::from_rgb(0x1E, 0x1E, 0x24);
    const PANEL_FILL: egui::Color32 = egui::Color32::from_rgb(0x25, 0x25, 0x2E);
    const EXTREME_FILL: egui::Color32 = egui::Color32::from_rgb(0x16, 0x16, 0x1C);
    const FAINT_FILL: egui::Color32 = egui::Color32::from_rgb(0x21, 0x21, 0x29);
    const SEPARATOR: egui::Color32 = egui::Color32::from_rgb(0x3A, 0x3A, 0x46);
    const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x6E, 0x9B, 0xB8);
    const ACCENT_DARK: egui::Color32 = egui::Color32::from_rgb(0x35, 0x58, 0x70);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        let visuals = &mut style.visuals;
        visuals.window_fill = WINDOW_FILL;
        visuals.panel_fill = PANEL_FILL;
        visuals.extreme_bg_color = EXTREME_FILL;
        visuals.faint_bg_color = FAINT_FILL;
        visuals.window_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.window_corner_radius = egui::CornerRadius::same(6);
        visuals.menu_corner_radius = egui::CornerRadius::same(6);
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, SEPARATOR);
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        visuals.widgets.active.bg_fill = ACCENT_DARK;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        visuals.selection.bg_fill = ACCENT_DARK;
        visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(186, 208, 224));
        visuals.hyperlink_color = ACCENT;
        visuals.warn_fg_color = STUDIO_WARN;
        visuals.error_fg_color = STUDIO_ERROR;
        style.spacing.item_spacing = egui::vec2(10.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
    });
}

/// First 7 characters of a commit SHA for compact display.
fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

impl eframe::App for SkillManagerApp {
    /// Called by the framework to save state before shutdown.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, self);
    }

    /// Called each time the UI needs repainting, which may be many times per second.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_update_results();
        self.poll_discover();
        egui::Panel::top("top_panel").show(ui, |ui| self.top_bar(ui));

        // Live summary; the panel draws its own separator line above the bar.
        egui::Panel::bottom("status_bar").show(ui, |ui| self.status_bar(ui));

        egui::Panel::left("sidebar")
            .default_size(260.0)
            .resizable(true)
            .show(ui, |ui| self.sidebar(ui));

        // The central panel is the region left after adding top/bottom and side panels.
        egui::CentralPanel::default().show(ui, |ui| match self.view {
            View::Installed => {
                // Detail pane as a card: panel fill, 1px subtle stroke,
                // 8px rounding, 16px inner margin. The Discover view keeps
                // its own layout and only inherits the theme.
                let fill = ui.style().visuals.panel_fill;
                let stroke = ui.style().visuals.window_stroke;
                egui::Frame::new()
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(16)
                    .show(ui, |ui| self.detail_pane(ui));
            }
            View::Discover => self.discover_pane(ui),
        });
    }
}
