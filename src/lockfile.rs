//! Provenance for installed skills, read from the Vercel `skills` CLI lock.
//!
//! Global installs made through the CLI record their origin in
//! `~/.agents/.skill-lock.json` (observed format version 3): for each skill
//! name the source repository (`owner/repo`), the installed commit and
//! timestamps. Reads join lock entries to installed skills; writes
//! (T3b update flow) rewrite one entry atomically, preserving every other
//! key so the CLI and this app share one source of truth.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::skills::SkillRoot;

/// Contents of `~/.agents/.skill-lock.json` after parsing.
///
/// Unknown top-level keys (e.g. `lastSelectedAgents`, `dismissed`) are
/// ignored so newer lock writers stay readable.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SkillLock {
    /// Observed lock format version (currently 3).
    pub version: u32,
    /// Lock entries keyed by skill name (the frontmatter `name`).
    #[serde(default)]
    pub skills: BTreeMap<String, LockEntry>,
}

/// One skill entry in the lock file: where it came from and when.
///
/// Unknown entry keys (e.g. `pluginName`) are ignored for the same
/// forward-compatibility reason as on [`SkillLock`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct LockEntry {
    /// Source repository as `owner/repo`.
    pub source: String,
    /// Source kind; only `"github"` can be update-checked.
    #[serde(rename = "sourceType")]
    pub source_type: String,
    /// Clone URL of the source repository.
    //
    // WHY: kept so the parsed model matches the lock file key-for-key;
    // the download URL is built from `source`, so this field is not read.
    #[expect(dead_code)]
    #[serde(rename = "sourceUrl")]
    pub source_url: String,
    /// Full commit SHA the skill was installed at.
    pub commit: String,
    /// Path of `SKILL.md` inside the source repository.
    ///
    /// Read by [`crate::apply`] to locate the skill folder in the tarball.
    #[serde(rename = "skillPath")]
    pub skill_path: String,
    /// Hash of the installed skill folder recorded by the CLI.
    // Reserved for T3b (download); parsed now so the model matches the lock.
    #[expect(dead_code)]
    #[serde(rename = "skillFolderHash")]
    pub skill_folder_hash: String,
    /// When the skill was installed (ISO-8601 as written by the CLI).
    #[serde(rename = "installedAt")]
    pub installed_at: String,
    /// When the skill was last updated (ISO-8601 as written by the CLI).
    // Reserved for T3b (download); parsed now so the model matches the lock.
    #[expect(dead_code)]
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

/// Returns the path of the global skills CLI lock file, if resolvable.
///
/// Reuses the one shared home helper in [`crate::skills`]; returns `None`
/// when the home directory cannot be determined.
pub fn lock_path() -> Option<PathBuf> {
    crate::skills::home_dir().map(|home| home.join(".agents").join(".skill-lock.json"))
}

/// Loads the skill lock at `path`.
///
/// Returns `Ok(None)` when the file does not exist (the CLI was never
/// used here), and `Err` naming the path plus the reason when the file
/// cannot be read or is not valid JSON.
pub fn load_skill_lock(path: &Path) -> Result<Option<SkillLock>, String> {
    match std::fs::read_to_string(path) {
        // The CLI was never used here: no lock is a normal state, not an error.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "cannot read skill lock at {}: {error}",
            path.display()
        )),
        Ok(content) => serde_json::from_str(&content)
            .map(Some)
            .map_err(|error| format!("cannot parse skill lock at {}: {error}", path.display())),
    }
}

/// Joins lock entries to installed skills by skill name.
///
/// A name present in several roots (a duplicate) is tracked only for the
/// skill whose root path is the `.agents/skills` directory; the other
/// copies stay untracked, since the lock records a single install target.
/// Skills with no lock entry stay untracked. Never touches `scan()`.
pub fn attach_lock(roots: &mut [SkillRoot], lock: Option<&SkillLock>) {
    let Some(lock) = lock else {
        // No lock means no provenance: clear any previous join.
        for root in roots.iter_mut() {
            for skill in root.skills.iter_mut() {
                skill.tracked = None;
            }
        }
        return;
    };
    // Count name occurrences first: only a duplicated name needs the
    // `.agents/skills` tie-break below; unique names join directly.
    // Keys are owned so the later mutable join holds no borrow on `roots`.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for root in roots.iter() {
        for skill in &root.skills {
            *counts.entry(skill.name.clone()).or_default() += 1;
        }
    }
    for root in roots.iter_mut() {
        // The lock records a single install target, which is the
        // `.agents/skills` root; other roots never receive its entry.
        let is_lock_target = is_agents_skills_root(&root.path);
        for skill in root.skills.iter_mut() {
            let duplicated = counts.get(skill.name.as_str()).is_some_and(|&n| n > 1);
            skill.tracked = match lock.skills.get(skill.name.as_str()) {
                Some(entry) if !duplicated || is_lock_target => Some(entry.clone()),
                _ => None,
            };
        }
    }
}

/// Whether `path` is the `.agents/skills` root the lock installs into.
///
/// Compares the last two path components so the check works on any OS.
/// Shared with the move flow ([`crate::skills::move_skill_dir`] UI), which
/// must compute the same tracking consequence as [`attach_lock`].
pub(crate) fn is_agents_skills_root(path: &Path) -> bool {
    let mut parts = path.components().rev();
    match (parts.next(), parts.next()) {
        (Some(last), Some(prev)) => last.as_os_str() == "skills" && prev.as_os_str() == ".agents",
        _ => false,
    }
}

/// Formats `time` as ISO-8601 UTC with millis (`YYYY-MM-DDTHH:MM:SS.sssZ`).
///
/// Extends the civil-from-days algorithm already used by
/// [`crate::skills::format_system_time`] with day-clock arithmetic, std-only.
pub fn now_iso8601_utc_millis() -> String {
    format_iso8601_millis(std::time::SystemTime::now())
}

/// Formats one timestamp the same way [`now_iso8601_utc_millis`] does.
fn format_iso8601_millis(time: std::time::SystemTime) -> String {
    let duration = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let (hour, minute, second) = ((secs % 86_400) / 3600, (secs % 3600) / 60, secs % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Converts days since 1970-01-01 to a calendar date (Hinnant's algorithm).
//
// WHY: duplicated from `skills.rs` (which is not allowed to change here)
// so lock writes stay std-only without a date dependency.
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

/// Milliseconds since the Unix epoch, for unique temp-file names.
fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// Process-wide lock serializing lock-file rewrites.
///
/// Concurrent applies to different skills would otherwise run unsynchronized
/// read-modify-write cycles on the same file, so the last writer silently
/// drops the other skill's commit/hash update. Held for the whole
/// read-modify-write of [`update_entry`] (and any future lock writer).
static LOCK_WRITE: Mutex<()> = Mutex::new(());

/// New lock entry for a freshly installed skill (T5 install flow).
///
/// Same keys the `skills` CLI writes, so the app and the CLI keep sharing
/// one source of truth; both dates are the install moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLockEntry {
    /// Source repository as `owner/repo`.
    pub source: String,
    /// Source kind; installs through this app are always `"github"`.
    pub source_type: String,
    /// Clone URL of the source repository.
    pub source_url: String,
    /// Full commit SHA the skill was installed at.
    pub commit: String,
    /// Path of `SKILL.md` inside the source repository.
    pub skill_path: String,
    /// Hash of the installed skill folder.
    pub skill_folder_hash: String,
    /// When the skill was installed (ISO-8601).
    pub installed_at: String,
    /// When the skill was last updated (ISO-8601); equals installed-at.
    pub updated_at: String,
    /// Skill id the entry was installed from (search result `skillId`).
    pub plugin_name: String,
}

/// Runs `mutate` against the lock file, then writes it back atomically.
///
/// Shared by [`update_entry`] (T3b: rewrite one entry) and [`add_entry`]
/// (T5: insert one entry): the whole read-modify-write runs under the
/// process-wide [`LOCK_WRITE`] mutex, unknown keys and other entries
/// survive untouched, and the write is atomic (pretty JSON with 2-space
/// indent plus trailing newline to `<lock_path>.tmp-<millis>`, one-time
/// copy to `<lock_path>.bak`, `fs::rename` over the original).
fn write_lock_file(
    lock_path: &Path,
    mutate: impl FnOnce(&mut serde_json::Value) -> Result<(), String>,
) -> Result<(), String> {
    // WHY: one apply in flight per path is not enough — two applies to
    // *different* skills still share this file, so the whole read-modify-
    // write runs under the process-wide lock; poisoning is impossible here
    // (no panic holds the guard), hence the poison is simply reclaimed.
    let _guard = LOCK_WRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let raw = std::fs::read_to_string(lock_path)
        .map_err(|error| format!("cannot read lock at {}: {error}", lock_path.display()))?;
    let mut value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|error| format!("cannot parse lock at {}: {error}", lock_path.display()))?;
    mutate(&mut value)?;
    // Two-space pretty JSON plus a trailing newline, like the CLI writes.
    let mut rendered = serde_json::to_string_pretty(&value)
        .map_err(|error| format!("cannot render lock at {}: {error}", lock_path.display()))?;
    rendered.push('\n');
    // Sibling temp name that keeps the original file name intact; the
    // thread id keeps two serialized writers inside the same millisecond
    // from colliding on one temp file.
    let tmp = {
        let mut name = lock_path.as_os_str().to_owned();
        name.push(format!(
            ".tmp-{}-{:?}",
            unix_millis(),
            std::thread::current().id()
        ));
        PathBuf::from(name)
    };
    std::fs::write(&tmp, rendered)
        .map_err(|error| format!("cannot write temp lock at {}: {error}", tmp.display()))?;
    let bak = {
        let mut name = lock_path.as_os_str().to_owned();
        name.push(".bak");
        PathBuf::from(name)
    };
    std::fs::copy(lock_path, &bak).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!(
            "cannot back up lock at {} to {}: {error}",
            lock_path.display(),
            bak.display()
        )
    })?;
    std::fs::rename(&tmp, lock_path).map_err(|error| {
        format!(
            "cannot replace lock at {} from {}: {error}",
            lock_path.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

/// Rewrites one lock entry's commit, folder hash and update time.
///
/// Behavior is unchanged from T3b: only the three keys move, everything
/// else (including unknown keys) survives via [`write_lock_file`].
pub fn update_entry(
    lock_path: &Path,
    name: &str,
    commit: &str,
    folder_hash: &str,
    now_iso: &str,
) -> Result<(), String> {
    write_lock_file(lock_path, |value| {
        let skills = value
            .get_mut("skills")
            .and_then(|skills| skills.as_object_mut());
        let Some(skills) = skills else {
            return Err(format!(
                "lock at {} has no `skills` map",
                lock_path.display()
            ));
        };
        let entry = skills.get_mut(name).and_then(|entry| entry.as_object_mut());
        let Some(entry) = entry else {
            return Err(format!(
                "lock at {} has no entry for `{name}`",
                lock_path.display()
            ));
        };
        entry.insert(
            "commit".to_owned(),
            serde_json::Value::String(commit.to_owned()),
        );
        entry.insert(
            "skillFolderHash".to_owned(),
            serde_json::Value::String(folder_hash.to_owned()),
        );
        entry.insert(
            "updatedAt".to_owned(),
            serde_json::Value::String(now_iso.to_owned()),
        );
        Ok(())
    })
}

/// Inserts a new lock entry for a freshly installed skill.
///
/// Errors when `name` is already present (the skill is installed — the
/// user should check for updates instead) and when `skills` is not a map.
/// Shares the atomic write path with [`update_entry`].
pub fn add_entry(lock_path: &Path, name: &str, entry: NewLockEntry) -> Result<(), String> {
    write_lock_file(lock_path, |value| {
        let skills = value
            .get_mut("skills")
            .and_then(|skills| skills.as_object_mut());
        let Some(skills) = skills else {
            return Err(format!(
                "lock at {} has no `skills` map",
                lock_path.display()
            ));
        };
        if skills.contains_key(name) {
            return Err(format!(
                "`{name}` is already installed — check for updates instead"
            ));
        }
        let mut object = serde_json::Map::new();
        object.insert(
            "source".to_owned(),
            serde_json::Value::String(entry.source.clone()),
        );
        object.insert(
            "sourceType".to_owned(),
            serde_json::Value::String(entry.source_type.clone()),
        );
        object.insert(
            "sourceUrl".to_owned(),
            serde_json::Value::String(entry.source_url.clone()),
        );
        object.insert(
            "commit".to_owned(),
            serde_json::Value::String(entry.commit.clone()),
        );
        object.insert(
            "skillPath".to_owned(),
            serde_json::Value::String(entry.skill_path.clone()),
        );
        object.insert(
            "skillFolderHash".to_owned(),
            serde_json::Value::String(entry.skill_folder_hash.clone()),
        );
        object.insert(
            "installedAt".to_owned(),
            serde_json::Value::String(entry.installed_at.clone()),
        );
        object.insert(
            "updatedAt".to_owned(),
            serde_json::Value::String(entry.updated_at.clone()),
        );
        object.insert(
            "pluginName".to_owned(),
            serde_json::Value::String(entry.plugin_name.clone()),
        );
        skills.insert(name.to_owned(), serde_json::Value::Object(object));
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::InstalledSkill;

    const V3_FIXTURE: &str = r#"{
      "version": 3,
      "skills": {
        "skill-a": {
          "source": "owner-a/repo-a",
          "sourceType": "github",
          "sourceUrl": "https://github.com/owner-a/repo-a.git",
          "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          "skillPath": "skills/skill-a/SKILL.md",
          "skillFolderHash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
          "installedAt": "2026-01-01T00:00:00Z",
          "updatedAt": "2026-02-01T00:00:00Z",
          "pluginName": "skill-a",
          "someFutureField": 42
        },
        "skill-b": {
          "source": "owner-b/repo-b",
          "sourceType": "github",
          "sourceUrl": "https://github.com/owner-b/repo-b.git",
          "commit": "cccccccccccccccccccccccccccccccccccccccc",
          "skillPath": "skills/skill-b/SKILL.md",
          "skillFolderHash": "dddddddddddddddddddddddddddddddddddddddd",
          "installedAt": "2026-03-01T00:00:00Z",
          "updatedAt": "2026-04-01T00:00:00Z",
          "pluginName": "skill-b"
        }
      },
      "lastSelectedAgents": ["pi"],
      "dismissed": {},
      "someFutureTopLevelKey": true
    }"#;

    /// Unique scratch directory for one lock test.
    fn temp_dir(suffix: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "rust-skill-manager-lock-test-{}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    fn test_skill(name: &str, root_path: &Path) -> InstalledSkill {
        InstalledSkill {
            name: name.to_owned(),
            description: "test skill".to_owned(),
            root_label: "test".to_owned(),
            root_path: root_path.to_path_buf(),
            path: root_path.join(name),
            file_count: 1,
            total_bytes: 10,
            modified: std::time::SystemTime::UNIX_EPOCH,
            valid: true,
            invalid_reason: None,
            author: None,
            version: None,
            tracked: None,
        }
    }

    fn test_entry(source: &str, commit: &str) -> LockEntry {
        LockEntry {
            source: source.to_owned(),
            source_type: "github".to_owned(),
            source_url: format!("https://github.com/{source}.git"),
            commit: commit.to_owned(),
            skill_path: "skills/x/SKILL.md".to_owned(),
            skill_folder_hash: "hash".to_owned(),
            installed_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-02-01T00:00:00Z".to_owned(),
        }
    }

    /// Two roots sharing one skill name plus one skill nobody tracks.
    fn duplicate_roots() -> Vec<SkillRoot> {
        let agents_path = PathBuf::from("/test-home/.agents/skills");
        let pi_path = PathBuf::from("/test-home/.pi/agent/skills");
        vec![
            SkillRoot {
                label: "~/.agents/skills".to_owned(),
                path: agents_path.clone(),
                present: true,
                skills: vec![
                    test_skill("dup-skill", &agents_path),
                    test_skill("lonely-skill", &agents_path),
                ],
            },
            SkillRoot {
                label: "~/.pi/agent/skills".to_owned(),
                path: pi_path.clone(),
                present: true,
                skills: vec![test_skill("dup-skill", &pi_path)],
            },
        ]
    }

    fn duplicate_lock() -> SkillLock {
        SkillLock {
            version: 3,
            skills: BTreeMap::from([(
                "dup-skill".to_owned(),
                test_entry("owner/repo", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            )]),
        }
    }

    #[test]
    fn load_skill_lock_should_parse_v3_fixture_with_two_entries() {
        let dir = temp_dir("parse");
        let path = dir.join("skill-lock.json");
        std::fs::write(&path, V3_FIXTURE).unwrap();

        let lock = load_skill_lock(&path).unwrap().unwrap();

        assert_eq!(lock.skills.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn load_skill_lock_should_return_none_when_file_is_missing() {
        let missing = temp_dir("missing").join("no-such-lock.json");

        let lock = load_skill_lock(&missing).unwrap();

        assert!(lock.is_none());
        cleanup(missing.parent().unwrap());
    }

    #[test]
    fn load_skill_lock_should_mention_path_when_json_is_malformed() {
        let dir = temp_dir("broken");
        let path = dir.join("skill-lock-broken.json");
        std::fs::write(&path, "{ not valid json").unwrap();

        let err = load_skill_lock(&path).unwrap_err();

        assert!(
            err.contains("skill-lock-broken.json"),
            "error should name the file: {err}"
        );
        cleanup(&dir);
    }

    #[test]
    fn attach_lock_should_track_duplicate_in_agents_skills_root() {
        let mut roots = duplicate_roots();
        let lock = duplicate_lock();

        attach_lock(&mut roots, Some(&lock));

        assert!(roots[0].skills[0].tracked.is_some());
    }

    #[test]
    fn attach_lock_should_leave_duplicate_in_other_root_untracked() {
        let mut roots = duplicate_roots();
        let lock = duplicate_lock();

        attach_lock(&mut roots, Some(&lock));

        assert!(roots[1].skills[0].tracked.is_none());
    }

    #[test]
    fn attach_lock_should_leave_skill_without_entry_untracked() {
        let mut roots = duplicate_roots();
        let lock = duplicate_lock();

        attach_lock(&mut roots, Some(&lock));

        assert!(roots[0].skills[1].tracked.is_none());
    }

    #[test]
    fn update_entry_should_change_only_three_fields_and_keep_unknown_keys() {
        let dir = temp_dir("update");
        let path = dir.join(".skill-lock.json");
        std::fs::write(&path, V3_FIXTURE).unwrap();

        update_entry(
            &path,
            "skill-a",
            "ffffffffffffffffffffffffffffffffffffffff",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "2026-12-04T03:55:18.218Z",
        )
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            value["skills"]["skill-a"]["commit"].as_str(),
            Some("ffffffffffffffffffffffffffffffffffffffff")
        );
        assert_eq!(
            value["skills"]["skill-a"]["skillFolderHash"].as_str(),
            Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
        );
        assert_eq!(
            value["skills"]["skill-a"]["updatedAt"].as_str(),
            Some("2026-12-04T03:55:18.218Z")
        );
        // Untouched entry and unknown keys survive.
        assert_eq!(
            value["skills"]["skill-b"]["commit"].as_str(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );
        assert_eq!(value["lastSelectedAgents"][0].as_str(), Some("pi"));
        assert_eq!(value["someFutureTopLevelKey"].as_bool(), Some(true));
        assert!(raw.ends_with('\n'));
        cleanup(&dir);
    }

    #[test]
    fn update_entry_should_fail_when_entry_or_skills_map_is_missing() {
        let dir = temp_dir("update-missing");
        let path = dir.join(".skill-lock.json");
        std::fs::write(&path, V3_FIXTURE).unwrap();

        let err = update_entry(
            &path,
            "no-such-skill",
            "ffffffffffffffffffffffffffffffffffffffff",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "2026-12-04T03:55:18.218Z",
        )
        .unwrap_err();

        assert!(
            err.contains("no-such-skill"),
            "error should name entry: {err}"
        );
        cleanup(&dir);
    }

    #[test]
    fn add_entry_should_insert_all_keys_and_preserve_unknown_keys() {
        let dir = temp_dir("add");
        let path = dir.join(".skill-lock.json");
        std::fs::write(&path, V3_FIXTURE).unwrap();
        let entry = NewLockEntry {
            source: "owner-c/repo-c".to_owned(),
            source_type: "github".to_owned(),
            source_url: "https://github.com/owner-c/repo-c.git".to_owned(),
            commit: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned(),
            skill_path: "skills/skill-c/SKILL.md".to_owned(),
            skill_folder_hash: "ffffffffffffffffffffffffffffffffffffffff".to_owned(),
            installed_at: "2026-12-04T00:00:00.000Z".to_owned(),
            updated_at: "2026-12-04T00:00:00.000Z".to_owned(),
            plugin_name: "skill-c".to_owned(),
        };

        add_entry(&path, "skill-c", entry).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let inserted = &value["skills"]["skill-c"];
        assert_eq!(inserted["source"].as_str(), Some("owner-c/repo-c"));
        assert_eq!(inserted["sourceType"].as_str(), Some("github"));
        assert_eq!(
            inserted["sourceUrl"].as_str(),
            Some("https://github.com/owner-c/repo-c.git")
        );
        assert_eq!(
            inserted["commit"].as_str(),
            Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
        );
        assert_eq!(
            inserted["skillPath"].as_str(),
            Some("skills/skill-c/SKILL.md")
        );
        assert_eq!(
            inserted["skillFolderHash"].as_str(),
            Some("ffffffffffffffffffffffffffffffffffffffff")
        );
        assert_eq!(
            inserted["installedAt"].as_str(),
            Some("2026-12-04T00:00:00.000Z")
        );
        assert_eq!(
            inserted["updatedAt"].as_str(),
            Some("2026-12-04T00:00:00.000Z")
        );
        assert_eq!(inserted["pluginName"].as_str(), Some("skill-c"));
        // Untouched entry and unknown keys survive.
        assert_eq!(
            value["skills"]["skill-a"]["commit"].as_str(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(value["lastSelectedAgents"][0].as_str(), Some("pi"));
        assert!(raw.ends_with('\n'));
        cleanup(&dir);
    }

    #[test]
    fn add_entry_should_reject_a_name_that_is_already_installed() {
        let dir = temp_dir("add-existing");
        let path = dir.join(".skill-lock.json");
        std::fs::write(&path, V3_FIXTURE).unwrap();
        let entry = NewLockEntry {
            source: "owner-x/repo-x".to_owned(),
            source_type: "github".to_owned(),
            source_url: "https://github.com/owner-x/repo-x.git".to_owned(),
            commit: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned(),
            skill_path: "skills/skill-a/SKILL.md".to_owned(),
            skill_folder_hash: "ffffffffffffffffffffffffffffffffffffffff".to_owned(),
            installed_at: "2026-12-04T00:00:00.000Z".to_owned(),
            updated_at: "2026-12-04T00:00:00.000Z".to_owned(),
            plugin_name: "skill-a".to_owned(),
        };

        let err = add_entry(&path, "skill-a", entry).unwrap_err();

        assert!(
            err.contains("already installed"),
            "error should refuse the duplicate: {err}"
        );
        cleanup(&dir);
    }

    #[test]
    fn add_entry_should_refuse_a_lock_without_a_skills_map() {
        let dir = temp_dir("add-no-map");
        let path = dir.join(".skill-lock.json");
        std::fs::write(&path, r#"{"version": 3, "skills": []}"#).unwrap();
        let entry = NewLockEntry {
            source: "owner-c/repo-c".to_owned(),
            source_type: "github".to_owned(),
            source_url: "https://github.com/owner-c/repo-c.git".to_owned(),
            commit: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned(),
            skill_path: "skills/skill-c/SKILL.md".to_owned(),
            skill_folder_hash: "ffffffffffffffffffffffffffffffffffffffff".to_owned(),
            installed_at: "2026-12-04T00:00:00.000Z".to_owned(),
            updated_at: "2026-12-04T00:00:00.000Z".to_owned(),
            plugin_name: "skill-c".to_owned(),
        };

        let err = add_entry(&path, "skill-c", entry).unwrap_err();

        assert!(
            err.contains("`skills`"),
            "error should name the missing map: {err}"
        );
        cleanup(&dir);
    }

    #[test]
    fn format_iso8601_millis_should_format_fixed_timestamp_with_millis() {
        use std::time::{Duration, UNIX_EPOCH};
        // 2026-12-04T03:55:18.218Z as Unix time (checked with `date -u`).
        let time = UNIX_EPOCH + Duration::new(1_796_356_518, 218_000_000);

        assert_eq!(format_iso8601_millis(time), "2026-12-04T03:55:18.218Z");
    }

    #[test]
    fn update_entry_should_keep_concurrent_updates_to_different_skills() {
        use std::sync::{Arc, Barrier};
        // Two threads rewrite two different entries 50 times each, starting
        // together so their read-modify-write cycles overlap; without a
        // process-wide lock the last writer silently drops the other's
        // commit/hash update.
        let dir = temp_dir("concurrent");
        let path = Arc::new(dir.join(".skill-lock.json"));
        std::fs::write(path.as_path(), V3_FIXTURE).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let worker = |name: &str, tag: &str| {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            let name = name.to_owned();
            let tag = tag.to_owned();
            std::thread::spawn(move || {
                barrier.wait();
                for index in 0..50 {
                    let commit = format!("{tag}-commit-{index:03}");
                    let hash = format!("{tag}-hash-{index:03}");
                    update_entry(&path, &name, &commit, &hash, "2026-12-04T00:00:00.000Z").unwrap();
                }
            })
        };
        let first = worker("skill-a", "a");
        let second = worker("skill-b", "b");
        first.join().unwrap();
        second.join().unwrap();

        let raw = std::fs::read_to_string(path.as_path()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            value["skills"]["skill-a"]["commit"].as_str(),
            Some("a-commit-049"),
            "concurrent rewrite dropped skill-a's last update"
        );
        assert_eq!(
            value["skills"]["skill-b"]["commit"].as_str(),
            Some("b-commit-049"),
            "concurrent rewrite dropped skill-b's last update"
        );
        cleanup(&dir);
    }
}
