//! Application state and UI for the skill manager.
//!
//! The data model here is a placeholder: a hand-written list of skills.
//! It exists so the shell of the app (sidebar, search, detail pane) can be
//! exercised before the real domain model lands.

use eframe::egui;

/// Derives Deserialize/Serialize so we can persist app state on shutdown.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(default)] // if we add new fields, give them default values when deserializing old state
pub struct SkillManagerApp {
    /// Text entered in the search box at the top of the sidebar.
    search: String,
    /// Name of the skill currently selected in the list, if any.
    selected: Option<String>,
    /// Placeholder data until the real data model lands.
    skills: Vec<Skill>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Skill {
    name: String,
    description: String,
}

impl Default for SkillManagerApp {
    fn default() -> Self {
        Self {
            search: String::new(),
            selected: None,
            skills: sample_skills(),
        }
    }
}

fn sample_skills() -> Vec<Skill> {
    [
        (
            "branch-pr",
            "Prepare pull requests using the target repository's contribution policy.",
        ),
        (
            "comment-writer",
            "Write warm, direct collaboration comments for PRs, issues and chat.",
        ),
        (
            "cognitive-doc-design",
            "Design guides and READMEs that reduce cognitive load.",
        ),
        (
            "issue-creation",
            "Create and triage GitHub issues from repository evidence.",
        ),
        (
            "work-unit-commits",
            "Plan commits as reviewable work units that keep tests and docs with code.",
        ),
    ]
    .into_iter()
    .map(|(name, description)| Skill {
        name: name.to_owned(),
        description: description.to_owned(),
    })
    .collect()
}

impl SkillManagerApp {
    /// Called once before the first frame.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // This is also where you can customize the look and feel of egui using
        // `cc.egui_ctx.set_visuals` and `cc.egui_ctx.set_fonts`.

        // Load previous app state (if any). Requires the `persistence` feature.
        if let Some(storage) = cc.storage {
            let app: Self = eframe::get_value(storage, eframe::APP_KEY).unwrap_or_default();
            log::debug!(
                "restored app state: {} skills, selected={:?}",
                app.skills.len(),
                app.selected
            );
            return app;
        }
        Self::default()
    }

    /// Skills matching the current search box (case-insensitive substring).
    fn visible_skills(&self) -> impl Iterator<Item = &Skill> {
        let query = self.search.trim().to_lowercase();
        self.skills.iter().filter(move |skill| {
            query.is_empty()
                || skill.name.to_lowercase().contains(&query)
                || skill.description.to_lowercase().contains(&query)
        })
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        // The top panel is often a good place for a menu bar:
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Quit").clicked() {
                    ui.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });

            egui::widgets::global_theme_preference_buttons(ui);
        });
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

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Collect the click first so we don't mutate `self` while iterating it.
            let mut clicked: Option<String> = None;
            for skill in self.visible_skills() {
                let is_selected = self.selected.as_deref() == Some(skill.name.as_str());
                if ui.selectable_label(is_selected, &skill.name).clicked() {
                    clicked = Some(skill.name.clone());
                }
            }
            if let Some(name) = clicked {
                self.selected = Some(name);
            }
        });
    }

    fn detail_pane(&mut self, ui: &mut egui::Ui) {
        let selected = self
            .selected
            .as_deref()
            .and_then(|name| self.skills.iter().find(|skill| skill.name == name));

        match selected {
            Some(skill) => {
                ui.heading(&skill.name);
                ui.add_space(6.0);
                ui.label(&skill.description);
            }
            None => {
                ui.centered_and_justified(|ui| {
                    ui.label(egui::RichText::new("Select a skill from the sidebar").weak());
                });
            }
        }
    }
}

impl eframe::App for SkillManagerApp {
    /// Called by the framework to save state before shutdown.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, self);
    }

    /// Called each time the UI needs repainting, which may be many times per second.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("top_panel").show(ui, |ui| self.top_bar(ui));

        egui::Panel::left("sidebar")
            .default_size(260.0)
            .resizable(true)
            .show(ui, |ui| self.sidebar(ui));

        // The central panel is the region left after adding top/bottom and side panels.
        egui::CentralPanel::default().show(ui, |ui| self.detail_pane(ui));
    }
}
