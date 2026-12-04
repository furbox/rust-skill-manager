//! Provenance for installed skills, read from the Vercel `skills` CLI lock.
//!
//! Global installs made through the CLI record their origin in
//! `~/.agents/.skill-lock.json` (observed format version 3): for each skill
//! name the source repository (`owner/repo`), the installed commit and
//! timestamps. This module only reads that file; skills installed by other
//! tools have no entry and stay untracked (see [`attach_lock`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
    // Reserved for T3b (download); parsed now so the model matches the lock.
    #[expect(dead_code)]
    #[serde(rename = "sourceUrl")]
    pub source_url: String,
    /// Full commit SHA the skill was installed at.
    pub commit: String,
    /// Path of `SKILL.md` inside the source repository.
    // Reserved for T3b (download); parsed now so the model matches the lock.
    #[expect(dead_code)]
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
fn is_agents_skills_root(path: &Path) -> bool {
    let mut parts = path.components().rev();
    match (parts.next(), parts.next()) {
        (Some(last), Some(prev)) => last.as_os_str() == "skills" && prev.as_os_str() == ".agents",
        _ => false,
    }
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
}
