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

use crate::lockfile;
use crate::skills::{self, InstalledSkill, SkillRoot};
use crate::updates::{self, UpdateStatus};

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
    /// Receives single-skill check results; polled every frame.
    #[serde(skip)]
    update_rx: Option<mpsc::Receiver<(PathBuf, UpdateStatus)>>,
    /// Shared sender cloned by each per-skill worker thread.
    #[serde(skip)]
    update_tx: Option<mpsc::Sender<(PathBuf, UpdateStatus)>>,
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
            update_rx: None,
            update_tx: None,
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

    /// Moves finished single-skill results into `statuses` (polled each frame).
    ///
    /// Results for paths no longer in the scan are ignored, so a late
    /// worker can never overwrite fresh state.
    fn poll_update_results(&mut self) {
        let Some(rx) = self.update_rx.as_ref() else {
            return;
        };
        // Drain every ready result; each worker sends exactly one message.
        while let Ok((path, status)) = rx.try_recv() {
            self.in_flight.remove(&path);
            let known = self
                .roots
                .iter()
                .flat_map(|root| &root.skills)
                .any(|skill| skill.path == path);
            if !known {
                continue;
            }
            self.statuses.insert(path.clone(), status);
            self.checked_at.insert(path, Instant::now());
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
            Some(UpdateStatus::Failed(reason)) => format!("check failed: {reason}"),
            Some(UpdateStatus::Checking) => "checking...".to_owned(),
            // Untracked skills show the static "No tracked source" line instead.
            Some(UpdateStatus::Untracked) => "no tracked source".to_owned(),
            Some(UpdateStatus::NotChecked) | None => "not checked yet".to_owned(),
        }
    }

    /// Total number of discovered skills across all roots.
    fn total_skills(&self) -> usize {
        self.roots.iter().map(|root| root.skills.len()).sum()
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

            egui::widgets::global_theme_preference_buttons(ui);
        });
    }

    /// Sidebar label for a skill: stable ASCII markers so no font glyphs are
    /// required (`[!]` invalid, `[dup]` duplicated name, `[ok]`/`[upd]`/
    /// `[err]`/`[chk]` update state, `[--]` untracked).
    fn sidebar_label(&self, skill: &InstalledSkill) -> String {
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
        label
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
                let mut header = format!("{} ({})", root.label, root.skills.len());
                if !root.present {
                    header.push_str(" (not present)");
                }
                ui.add_space(4.0);
                ui.strong(header);
                if !root.present {
                    continue;
                }
                let mut shown = 0;
                for skill in &root.skills {
                    if !Self::matches_query(skill, &query) {
                        continue;
                    }
                    shown += 1;
                    let is_selected = self.selected.as_deref() == Some(skill.name.as_str());
                    if ui
                        .selectable_label(is_selected, self.sidebar_label(skill))
                        .clicked()
                    {
                        clicked = Some(skill.name.clone());
                    }
                }
                if shown == 0 {
                    ui.label(egui::RichText::new("no matches").weak());
                }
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
                .color(egui::Color32::RED)
                .strong(),
            );
        }
        if is_duplicate {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Duplicate name: this skill exists in more than one place.")
                    .color(egui::Color32::YELLOW)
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
                        .add_enabled(!checking, egui::Button::new(label))
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.start_single_check(&skill, &ctx);
                    }
                }
            }
        }
    }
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
        egui::Panel::top("top_panel").show(ui, |ui| self.top_bar(ui));

        egui::Panel::left("sidebar")
            .default_size(260.0)
            .resizable(true)
            .show(ui, |ui| self.sidebar(ui));

        // The central panel is the region left after adding top/bottom and side panels.
        egui::CentralPanel::default().show(ui, |ui| self.detail_pane(ui));
    }
}
