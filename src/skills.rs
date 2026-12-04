//! Installed-skill discovery for the skill manager.
//!
//! Scans the Pi global-skill roots for directories containing a `SKILL.md`
//! file, parses each file's frontmatter with std only, and reports
//! per-skill validity so one bad skill never aborts the whole scan.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::lockfile::LockEntry;

/// A single skill directory found on disk.
#[derive(Debug, Clone)]
pub struct InstalledSkill {
    /// Skill name from frontmatter (`name`), or the directory name when invalid.
    pub name: String,
    /// Skill description from frontmatter (`description`).
    pub description: String,
    /// Short human label of the root this skill was found in.
    pub root_label: String,
    /// Filesystem path of the root this skill was found in.
    pub root_path: PathBuf,
    /// Filesystem path of the skill directory itself.
    pub path: PathBuf,
    /// Number of files under the skill directory, including `SKILL.md`.
    pub file_count: u64,
    /// Total size in bytes of all files under the skill directory.
    pub total_bytes: u64,
    /// Modification time of the `SKILL.md` file.
    pub modified: SystemTime,
    /// Whether the skill has usable frontmatter.
    pub valid: bool,
    /// Why the skill is invalid, when it is.
    pub invalid_reason: Option<String>,
    /// Optional author from the nested `metadata` map.
    pub author: Option<String>,
    /// Optional version from the nested `metadata` map.
    pub version: Option<String>,
    /// Provenance from the skills CLI lock, when this skill is tracked.
    ///
    /// Filled by [`crate::lockfile::attach_lock`], never by [`scan`]:
    /// `None` means the skill was not installed through the lock-tracked
    /// path and therefore has no known source to check for updates.
    pub tracked: Option<LockEntry>,
}

/// One scan root and the skills found inside it.
#[derive(Debug)]
pub struct SkillRoot {
    /// Short human label, e.g. `~/.pi/agent/skills`.
    pub label: String,
    /// Filesystem path that was scanned.
    pub path: PathBuf,
    /// Whether the directory exists on this machine.
    pub present: bool,
    /// Skills discovered under the root.
    pub skills: Vec<InstalledSkill>,
}

/// Frontmatter values every valid skill must provide.
#[derive(Debug)]
pub struct Frontmatter {
    /// Skill name from the `name` key.
    pub name: String,
    /// Skill description from the `description` key.
    pub description: String,
    /// Optional author from the nested `metadata` map.
    pub author: Option<String>,
    /// Optional version from the nested `metadata` map.
    pub version: Option<String>,
}

/// Parses the frontmatter of a `SKILL.md` document.
///
/// The frontmatter is the text between the opening `---` line and the next
/// `---` line. Understands `key: value` lines with optionally quoted values,
/// folded (`>`, `>-`, `>+`) and literal (`|`, `|-`, `|+`) multi-line
/// descriptions, and a nested `metadata` map carrying `author`/`version`.
///
/// Returns the extracted values, or a human-readable reason when the
/// document has no frontmatter or a required field is missing or empty.
pub fn parse_frontmatter(content: &str) -> Result<Frontmatter, String> {
    let Some(lines) = extract_frontmatter_lines(content) else {
        return Err("invalid SKILL.md: missing frontmatter (`---` block)".to_owned());
    };

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut author: Option<String> = None;
    let mut version: Option<String> = None;
    let mut in_metadata = false;

    // Index loop: block scalars consume the lines that follow them.
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        if line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let trimmed = line.trim();
        if indented {
            // Continuation lines of a block scalar are consumed above, so an
            // indented line here only belongs to the nested `metadata` map.
            if in_metadata && let Some((key, value)) = split_key_value(trimmed) {
                let value = unquote(value);
                if key == "author" && author.is_none() {
                    author = Some(value);
                } else if key == "version" && version.is_none() {
                    version = Some(value);
                }
            }
            continue;
        }
        in_metadata = false;
        let Some((key, value)) = split_key_value(trimmed) else {
            continue;
        };
        match key {
            "name" => {
                name = Some(unquote(value));
            }
            "description" => {
                let value = value.trim();
                if value.starts_with('>') || value.starts_with('|') {
                    let literal = value.starts_with('|');
                    description = Some(read_block_scalar(&lines, &mut index, literal, value));
                } else {
                    description = Some(unquote(value));
                }
            }
            "metadata" => {
                // Only a bare `metadata:` line opens the nested map; an
                // inline value is not a map and is ignored.
                if value.trim().is_empty() {
                    in_metadata = true;
                }
            }
            // A top-level `author`/`version` is accepted as a fallback so
            // frontmatter without a `metadata` map still reports provenance.
            "author" if author.is_none() => {
                author = Some(unquote(value));
            }
            "version" if version.is_none() => {
                version = Some(unquote(value));
            }
            _ => {}
        }
    }

    match (name, description) {
        (Some(name), Some(description)) if !name.is_empty() && !description.is_empty() => {
            Ok(Frontmatter {
                name,
                description,
                author: author.filter(|value| !value.is_empty()),
                version: version.filter(|value| !value.is_empty()),
            })
        }
        (name, _) if name.as_deref().is_none_or(str::is_empty) => {
            Err("invalid SKILL.md: missing required field `name`".to_owned())
        }
        _ => Err("invalid SKILL.md: missing required field `description`".to_owned()),
    }
}

/// Returns the lines between the opening `---` line and the next `---` line.
fn extract_frontmatter_lines(content: &str) -> Option<Vec<&str>> {
    let mut lines = content.lines();
    // Leading blank lines are tolerated; the first non-empty line must open.
    let mut opened = false;
    for line in lines.by_ref() {
        if line.trim().is_empty() {
            continue;
        }
        if line.trim() == "---" {
            opened = true;
        }
        break;
    }
    if !opened {
        return None;
    }
    let mut collected = Vec::new();
    for line in lines {
        if line.trim() == "---" {
            return Some(collected);
        }
        collected.push(line);
    }
    // An unclosed fence is not a frontmatter block.
    None
}

/// Splits a `key: value` line at the first colon.
fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let colon = line.find(':')?;
    let key = line[..colon].trim();
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    Some((key, line[colon + 1..].trim()))
}

/// Strips one pair of matching single or double quotes.
fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let (first, last) = (bytes[0], bytes[bytes.len() - 1]);
        if first == last && (first == b'"' || first == b'\'') {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

/// Reads the indented lines following a `>`/`|` description header.
///
/// `index` points past the header on entry and past the block on exit.
/// Folded (`>`) lines are joined with spaces, literal (`|`) lines keep their
/// newlines; a same-line remainder after the style marker seeds the block.
fn read_block_scalar(lines: &[&str], index: &mut usize, literal: bool, header: &str) -> String {
    let mut collected: Vec<String> = Vec::new();
    let remainder = header[1..]
        .trim_start_matches(['-', '+'])
        .trim_start_matches(char::is_numeric)
        .trim();
    if !remainder.is_empty() {
        collected.push(unquote(remainder));
    }
    while *index < lines.len() {
        let line = lines[*index];
        if line.trim().is_empty() {
            // A blank line inside a literal block is a paragraph break; in a
            // folded block it carries no text and is skipped.
            if literal {
                collected.push(String::new());
            }
            *index += 1;
            continue;
        }
        if !(line.starts_with(' ') || line.starts_with('\t')) {
            break;
        }
        collected.push(line.trim().to_owned());
        *index += 1;
    }
    // Trailing blank lines are fence padding, not content.
    while collected.last().is_some_and(String::is_empty) {
        collected.pop();
    }
    if literal {
        collected.join("\n")
    } else {
        collected.join(" ")
    }
}

/// Returns the current user's home directory, if it can be determined.
///
/// `%USERPROFILE%` wins on Windows and `$HOME` elsewhere; each is tried as
/// a fallback on the other platform, plus `%HOMEDRIVE%%HOMEPATH%` on
/// Windows, so a single unset variable does not lose the roots.
pub(crate) fn home_dir() -> Option<PathBuf> {
    let candidate = std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    if candidate.is_some() {
        return candidate;
    }
    #[cfg(windows)]
    {
        match (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
            (Some(drive), Some(path)) => {
                let mut home = PathBuf::from(drive);
                home.push(path);
                if home.as_os_str().is_empty() {
                    None
                } else {
                    Some(home)
                }
            }
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns the default global-skill roots for this machine.
///
/// When the home directory cannot be determined there is nothing sensible
/// to scan, so the result is empty and every caller sees zero roots.
pub fn default_roots() -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    [".pi/agent/skills", ".agents/skills"]
        .iter()
        .map(|suffix| home.join(suffix))
        .collect()
}

/// Shortens a root path against the home directory for display.
fn root_label(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(relative) = path.strip_prefix(home)
        && !relative.as_os_str().is_empty()
    {
        let mut label = String::from("~/");
        label.push_str(&relative.to_string_lossy().replace('\\', "/"));
        return label;
    }
    path.to_string_lossy().replace('\\', "/")
}

/// Scans each root for skill directories without ever panicking on bad input.
///
/// A missing root yields `present: false` with no skills. Unreadable
/// subdirectories are skipped, and a skill whose `SKILL.md` cannot be read
/// or parsed becomes `valid: false` with a reason instead of aborting.
pub fn scan(roots: &[PathBuf]) -> Vec<SkillRoot> {
    let home = home_dir();
    roots
        .iter()
        .map(|path| scan_one_root(path, home.as_deref()))
        .collect()
}

/// Scans a single root directory.
fn scan_one_root(path: &Path, home: Option<&Path>) -> SkillRoot {
    let label = root_label(path, home);
    if !path.is_dir() {
        return SkillRoot {
            label,
            path: path.to_path_buf(),
            present: false,
            skills: Vec::new(),
        };
    }
    let mut skills = Vec::new();
    visit_dir(path, path, &label, &mut skills);
    // Stable order keeps the sidebar deterministic across rescans.
    skills.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });
    SkillRoot {
        label,
        path: path.to_path_buf(),
        present: true,
        skills,
    }
}

/// Records every directory containing a `SKILL.md` file, recursing into all
/// subdirectories; entries that cannot be read are skipped in place.
fn visit_dir(dir: &Path, root_path: &Path, root_label: &str, out: &mut Vec<InstalledSkill>) {
    if dir.join("SKILL.md").is_file() {
        out.push(load_skill(dir, root_path, root_label));
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        // `file_type` does not follow symlinks, so a linked directory reads
        // as a symlink and is never recursed into: no cycle risk.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            // Hidden directories are never skills: they hold VCS data or this
            // app's own `.<name>.backup-*` / `.<name>.incoming-*` work folders.
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            if !hidden {
                visit_dir(&entry.path(), root_path, root_label, out);
            }
        }
    }
}

/// Loads one skill directory; unreadable or invalid input becomes an
/// invalid skill carrying the reason, never an error or panic.
fn load_skill(dir: &Path, root_path: &Path, root_label: &str) -> InstalledSkill {
    // The directory name identifies the skill in the UI when frontmatter is
    // missing or broken, so the entry is still findable.
    let fallback_name: String = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_owned());
    let (file_count, total_bytes) = dir_stats(dir);
    let skill_file = dir.join("SKILL.md");
    let modified = std::fs::metadata(&skill_file)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(UNIX_EPOCH);

    let mut skill = InstalledSkill {
        name: fallback_name,
        description: String::new(),
        root_label: root_label.to_owned(),
        root_path: root_path.to_path_buf(),
        path: dir.to_path_buf(),
        file_count,
        total_bytes,
        modified,
        valid: false,
        invalid_reason: None,
        author: None,
        version: None,
        // Provenance joins later via `attach_lock`; scanning stays lock-free.
        tracked: None,
    };
    let content = match std::fs::read_to_string(&skill_file) {
        Ok(content) => content,
        Err(error) => {
            skill.invalid_reason = Some(format!("cannot read SKILL.md: {error}"));
            return skill;
        }
    };
    match parse_frontmatter(&content) {
        Ok(frontmatter) => {
            skill.name = frontmatter.name;
            skill.description = frontmatter.description;
            skill.author = frontmatter.author;
            skill.version = frontmatter.version;
            skill.valid = true;
        }
        Err(reason) => {
            skill.invalid_reason = Some(reason);
        }
    }
    skill
}

/// Counts every file under a directory and sums their sizes; unreadable
/// entries contribute nothing instead of failing the skill.
fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut file_count = 0;
    let mut total_bytes = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                file_count += 1;
                total_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (file_count, total_bytes)
}

/// Moves an installed skill folder from `src` into `dest_root`.
///
/// The folder keeps its name (`src`'s final component, which must exist);
/// refuses when `dest_root` already contains that name. A plain
/// `fs::rename` performs the move with no copy fallback: both roots live
/// under the user profile on the same volume, so a cross-device move
/// cannot happen in normal use and a copy would risk leaving two halves
/// behind instead of failing loudly.
///
/// Returns the new location on success; errors name both paths (or the
/// existing destination) and move nothing. Lock entries are name-keyed,
/// so no lock edit is needed — [`crate::lockfile::attach_lock`] re-joins
/// on the next rescan.
pub fn move_skill_dir(src: &Path, dest_root: &Path) -> Result<PathBuf, String> {
    let Some(name) = src.file_name().map(|name| name.to_owned()) else {
        return Err(format!(
            "cannot move skill: {} has no folder name",
            src.display()
        ));
    };
    let name_str = name.to_string_lossy();
    let dest = dest_root.join(name.as_os_str());
    if dest.exists() {
        return Err(format!(
            "cannot move {}: {} already exists in {}",
            src.display(),
            name_str,
            dest_root.display()
        ));
    }
    std::fs::rename(src, &dest).map_err(|error| {
        format!(
            "cannot move {} to {}: {error}",
            src.display(),
            dest.display()
        )
    })?;
    Ok(dest)
}

/// Returns the skill names that appear more than once across all roots.
///
/// Counts every discovered skill, whether valid or not, since a repeated
/// name is ambiguous in the UI either way.
pub fn duplicate_names(roots: &[SkillRoot]) -> HashSet<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for root in roots {
        for skill in &root.skills {
            *counts.entry(skill.name.as_str()).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// Formats a byte count as a human-readable size.
pub fn format_bytes(bytes: u64) -> String {
    const UNIT: f64 = 1024.0;
    let bytes = bytes as f64;
    if bytes < UNIT {
        format!("{} B", bytes as u64)
    } else if bytes < UNIT * UNIT {
        format!("{:.1} KB", bytes / UNIT)
    } else if bytes < UNIT * UNIT * UNIT {
        format!("{:.1} MB", bytes / (UNIT * UNIT))
    } else {
        format!("{:.1} GB", bytes / (UNIT * UNIT * UNIT))
    }
}

/// Formats a timestamp as `YYYY-MM-DD HH:MM` in UTC, std-only.
pub fn format_system_time(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let (hour, minute) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// Converts days since 1970-01-01 to a calendar date (Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(suffix: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "rust-skill-manager-test-{}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill_md(root: &Path, skill_dir: &str, content: &str) -> PathBuf {
        let dir = root.join(skill_dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), content).unwrap();
        dir
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn move_skill_dir_should_relocate_the_folder_with_contents_intact() {
        let first = temp_root("move-src");
        let second = temp_root("move-dst");
        let src = write_skill_md(
            &first,
            "move-me",
            "---\nname: move-me\ndescription: portable\n---\n",
        );
        std::fs::write(src.join("extra.md"), "extra\n").unwrap();

        let dest = move_skill_dir(&src, &second).unwrap();

        assert_eq!(dest, second.join("move-me"));
        assert!(!src.exists(), "the source folder must be gone after rename");
        assert!(dest.join("SKILL.md").is_file());
        assert_eq!(
            std::fs::read_to_string(dest.join("extra.md")).unwrap(),
            "extra\n"
        );
        let roots = scan(&[first.clone(), second.clone()]);
        let found: Vec<_> = roots
            .iter()
            .flat_map(|root| &root.skills)
            .filter(|skill| skill.name == "move-me")
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].root_path, second);
        cleanup(&first);
        cleanup(&second);
    }

    #[test]
    fn move_skill_dir_should_refuse_when_the_destination_name_exists() {
        let first = temp_root("move-clash-src");
        let second = temp_root("move-clash-dst");
        let src = write_skill_md(
            &first,
            "clash",
            "---\nname: clash\ndescription: source copy\n---\n",
        );
        write_skill_md(
            &second,
            "clash",
            "---\nname: clash\ndescription: destination copy\n---\n",
        );

        let err = move_skill_dir(&src, &second).unwrap_err();

        assert!(
            err.contains("already exists"),
            "refusal must name the clash: {err}"
        );
        assert!(
            src.join("SKILL.md").is_file(),
            "nothing must move on refusal"
        );
        assert_eq!(
            std::fs::read_to_string(second.join("clash").join("SKILL.md")).unwrap(),
            "---\nname: clash\ndescription: destination copy\n---\n"
        );
        cleanup(&first);
        cleanup(&second);
    }

    #[test]
    fn move_skill_dir_should_fail_for_a_missing_source() {
        let first = temp_root("move-missing");
        let second = temp_root("move-missing-dst");
        let missing = first.join("no-such-skill");

        let err = move_skill_dir(&missing, &second).unwrap_err();

        assert!(!err.is_empty(), "a missing source must fail with a reason");
        cleanup(&first);
        cleanup(&second);
    }

    #[test]
    fn parse_frontmatter_should_unquote_single_and_double_quoted_values() {
        let content = "---\nname: \"my skill\"\ndescription: 'a quoted description'\n---\nbody\n";

        let parsed = parse_frontmatter(content).unwrap();

        assert_eq!(parsed.name, "my skill");
        assert_eq!(parsed.description, "a quoted description");
    }

    #[test]
    fn parse_frontmatter_should_fold_greater_than_block_into_single_line() {
        let content = "---\nname: folded\ndescription: >\n  line one\n  line two\n---\nbody\n";

        let parsed = parse_frontmatter(content).unwrap();

        assert_eq!(parsed.description, "line one line two");
    }

    #[test]
    fn parse_frontmatter_should_preserve_newlines_in_literal_block() {
        let content = "---\nname: literal\ndescription: |\n  line one\n  line two\n---\nbody\n";

        let parsed = parse_frontmatter(content).unwrap();

        assert_eq!(parsed.description, "line one\nline two");
    }

    #[test]
    fn parse_frontmatter_should_read_author_and_version_from_metadata() {
        let content = "---\nname: meta\ndescription: desc\nmetadata:\n  author: apollo\n  version: \"1.2.3\"\n---\nbody\n";

        let parsed = parse_frontmatter(content).unwrap();

        assert_eq!(parsed.author.as_deref(), Some("apollo"));
        assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn parse_frontmatter_should_reject_skill_without_name() {
        let content = "---\ndescription: has no name\n---\nbody\n";

        let err = parse_frontmatter(content).unwrap_err();

        assert!(err.contains("name"), "reason should name the field: {err}");
    }

    #[test]
    fn parse_frontmatter_should_reject_content_without_frontmatter() {
        let content = "# just a markdown file\nno frontmatter here\n";

        let err = parse_frontmatter(content).unwrap_err();

        assert!(
            err.contains("frontmatter"),
            "reason should mention frontmatter: {err}"
        );
    }

    #[test]
    fn scan_should_discover_two_skills_in_temporary_root() {
        let root = temp_root("discover");
        write_skill_md(
            &root,
            "skill-a",
            "---\nname: skill-a\ndescription: first\n---\n",
        );
        write_skill_md(
            &root,
            "skill-b",
            "---\nname: skill-b\ndescription: second\n---\n",
        );

        let roots = scan(std::slice::from_ref(&root));

        assert_eq!(roots[0].skills.len(), 2);
        cleanup(&root);
    }

    #[test]
    fn scan_should_skip_hidden_directories() {
        let root = temp_root("hidden");
        write_skill_md(
            &root,
            "visible",
            "---\nname: visible\ndescription: shown\n---\n",
        );
        write_skill_md(
            &root,
            ".visible.backup-123",
            "---\nname: visible\ndescription: stale copy\n---\n",
        );

        let roots = scan(std::slice::from_ref(&root));

        let names: Vec<&str> = roots[0]
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, ["visible"]);
        cleanup(&root);
    }

    #[test]
    fn scan_should_flag_name_present_in_two_roots_as_duplicate() {
        let first = temp_root("dup-first");
        let second = temp_root("dup-second");
        write_skill_md(&first, "a", "---\nname: same-name\ndescription: one\n---\n");
        write_skill_md(
            &second,
            "b",
            "---\nname: same-name\ndescription: two\n---\n",
        );

        let roots = scan(&[first.clone(), second.clone()]);
        let duplicates = duplicate_names(&roots);

        assert!(duplicates.contains("same-name"));
        cleanup(&first);
        cleanup(&second);
    }

    #[test]
    fn scan_should_report_missing_root_as_not_present() {
        let missing = std::env::temp_dir().join(format!(
            "rust-skill-manager-test-{}-missing",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);

        let roots = scan(std::slice::from_ref(&missing));

        assert!(!roots[0].present);
        assert!(roots[0].skills.is_empty());
    }
}
