//! Installation of a discovered skill into `~/.agents/skills`.
//!
//! Unlike the update flow in [`crate::apply`], there is nothing to back up:
//! an existing destination folder refuses the install instead. Files land
//! first, then the lock entry is added; a lock failure after the move keeps
//! the folder and reports [`InstallOutcome::InstalledWithoutLock`].
//!
//! The download step is injected ([`install_skill_with_download`]) so tests
//! can stage an in-memory tarball instead of hitting the network; the public
//! [`install_skill`] wires in the real GitHub tarball download.

use std::path::{Path, PathBuf};

use crate::discover::SearchHit;
use crate::lockfile::{self, LockEntry, NewLockEntry};

/// Outcome of [`install_skill`]: where the skill landed, and whether the
/// lock entry made it too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Files installed and the lock entry added.
    Installed {
        /// Skill folder now in place under the destination root.
        folder: PathBuf,
    },
    /// Files installed but the lock write failed: the folder stays in
    /// place (it must NOT be deleted) and `reason` tells the user to
    /// rescan — updates will show "untracked" until the entry is added.
    ///
    /// `key` + `entry` carry everything [`crate::lockfile::add_entry`]
    /// needs for the "Retry lock write" repair path, so a retry never
    /// re-derives data from disk.
    InstalledWithoutLock {
        /// Skill folder now in place under the destination root.
        folder: PathBuf,
        /// Why the lock entry is missing.
        reason: String,
        /// Lock key the entry would be stored under (frontmatter name).
        key: String,
        /// Prepared lock entry for the retry (boxed: the other variant
        /// holds only a path, so an inline entry would balloon the enum).
        entry: Box<NewLockEntry>,
    },
}

/// Installs `hit` at `head_commit` into `dest_root`, recording provenance.
///
/// `dir_prefix` is the skill folder inside the source repo (from
/// [`crate::discover::resolve_skill_path`], empty for a repo-root skill);
/// the installed folder name is its last segment, or `skill_id` when the
/// prefix is empty. Refuses when the destination folder already exists.
/// Uses the real GitHub tarball download; see
/// [`install_skill_with_download`] for the injectable core.
pub fn install_skill(
    hit: &SearchHit,
    dir_prefix: &str,
    head_commit: &str,
    dest_root: &Path,
    lock_path: &Path,
) -> Result<InstallOutcome, String> {
    install_skill_with_download(
        hit,
        dir_prefix,
        head_commit,
        dest_root,
        lock_path,
        crate::apply::download_skill_folder,
    )
}

/// Installs `hit`, downloading through `download` instead of the network.
///
/// Same contract as [`install_skill`], except the tarball step runs the
/// injected `download` (which must behave like
/// [`crate::apply::download_skill_folder`]: fill `dest`, which must contain
/// `SKILL.md` afterwards, and remove nothing itself). Kept small so tests
/// can stage folders without network access.
fn install_skill_with_download(
    hit: &SearchHit,
    dir_prefix: &str,
    head_commit: &str,
    dest_root: &Path,
    lock_path: &Path,
    download: impl FnOnce(&LockEntry, &str, &Path) -> Result<(), String>,
) -> Result<InstallOutcome, String> {
    let dir_name = install_dir_name(dir_prefix, &hit.skill_id)?;
    let dest = dest_root.join(&dir_name);
    if dest.exists() {
        return Err(format!(
            "cannot install `{}`: {} already exists",
            hit.skill_id,
            dest.display()
        ));
    }
    std::fs::create_dir_all(dest_root)
        .map_err(|error| format!("cannot create {}: {error}", dest_root.display()))?;
    // Sibling temp folder, like the update flow's incoming dir; a stale one
    // from a crashed run must not mix with fresh content.
    let incoming = dest_root.join(format!(".{dir_name}.incoming-{}", unix_millis()));
    let _ = std::fs::remove_dir_all(&incoming);
    // The synthetic entry carries what the download needs: the source repo
    // plus the skill folder path at the new commit.
    let entry = LockEntry {
        source: hit.source.clone(),
        source_type: "github".to_owned(),
        source_url: format!("https://github.com/{}.git", hit.source),
        commit: head_commit.to_owned(),
        skill_path: format!("{dir_prefix}SKILL.md"),
        skill_folder_hash: String::new(),
        installed_at: String::new(),
        updated_at: String::new(),
    };
    if let Err(error) = download(&entry, head_commit, &incoming) {
        let _ = std::fs::remove_dir_all(&incoming);
        return Err(format!("cannot download skill `{}`: {error}", hit.skill_id));
    }
    if !incoming.join("SKILL.md").is_file() {
        let _ = std::fs::remove_dir_all(&incoming);
        return Err(format!(
            "downloaded skill `{}` has no SKILL.md",
            hit.skill_id
        ));
    }
    // Hashed before the move (content-based, so the value holds after the
    // rename); a hash failure removes the staged folder and returns `Err`.
    let folder_hash = match crate::skillhash::skill_folder_hash(&incoming) {
        Ok(hash) => hash,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&incoming);
            return Err(format!("cannot hash {}: {error}", incoming.display()));
        }
    };
    // No backup: nothing pre-existed (an existing `dest` refused above), so
    // a plain rename is the atomic move into place.
    if let Err(error) = std::fs::rename(&incoming, &dest) {
        let _ = std::fs::remove_dir_all(&incoming);
        return Err(format!(
            "cannot move {} into place: {error}",
            incoming.display()
        ));
    }
    // The lock key is the installed frontmatter name — what `attach_lock`
    // joins on — falling back to the folder name when unreadable.
    let key = lock_key(&dest, &dir_name);
    let now = lockfile::now_iso8601_utc_millis();
    let new_entry = NewLockEntry {
        source: hit.source.clone(),
        source_type: "github".to_owned(),
        source_url: format!("https://github.com/{}.git", hit.source),
        commit: head_commit.to_owned(),
        skill_path: format!("{dir_prefix}SKILL.md"),
        skill_folder_hash: folder_hash,
        installed_at: now.clone(),
        updated_at: now,
        plugin_name: hit.skill_id.clone(),
    };
    match lockfile::add_entry(lock_path, &key, new_entry.clone()) {
        Ok(()) => Ok(InstallOutcome::Installed { folder: dest }),
        Err(reason) => Ok(InstallOutcome::InstalledWithoutLock {
            folder: dest,
            reason: format!(
                "installed but the lock entry is missing: {reason}; \
                 rescan to see it — updates will show \"untracked\" until the entry is added"
            ),
            key,
            entry: Box::new(new_entry),
        }),
    }
}

/// Folder name for the install: the last segment of `dir_prefix`, or
/// `skill_id` when the skill lives at the repo root (empty prefix).
///
/// Shared with the UI so the confirmation modal shows the real destination.
///
/// Both inputs come from remote data (skills.sh search + GitHub tree), so
/// every segment must be a plain directory name: anything else (empty,
/// `.`, `..`, or characters outside `[A-Za-z0-9._-]`) is refused instead of
/// letting the destination escape `dest_root`.
pub(crate) fn install_dir_name(dir_prefix: &str, skill_id: &str) -> Result<String, String> {
    for segment in
        std::iter::once(skill_id).chain(dir_prefix.split('/').filter(|part| !part.is_empty()))
    {
        let plain = !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
            && segment != "."
            && segment != "..";
        if !plain {
            return Err(format!(
                "refusing to install: unsafe skill path segment `{segment}`"
            ));
        }
    }
    let trimmed = dir_prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(skill_id.to_owned());
    }
    Ok(trimmed.rsplit('/').next().unwrap_or(skill_id).to_owned())
}

/// Lock key for the installed skill: its frontmatter name, or the folder
/// name when the frontmatter cannot be read.
fn lock_key(dest: &Path, fallback: &str) -> String {
    std::fs::read_to_string(dest.join("SKILL.md"))
        .ok()
        .and_then(|content| crate::skills::parse_frontmatter(&content).ok())
        .map(|frontmatter| frontmatter.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

/// Milliseconds since the Unix epoch, for unique sibling names.
fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Lock fixture with an empty `skills` map plus an unknown top-level key.
    const EMPTY_LOCK_FIXTURE: &str =
        r#"{"version": 3, "skills": {}, "someFutureTopLevelKey": true}"#;

    /// Unique scratch directory for one install test; removed by the caller.
    fn temp_dir(suffix: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "rust-skill-manager-install-test-{}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    fn test_hit() -> SearchHit {
        SearchHit {
            id: "owner-a/repo-a/new-skill".to_owned(),
            source: "owner-a/repo-a".to_owned(),
            skill_id: "new-skill".to_owned(),
            name: "New Skill".to_owned(),
            installs: 7,
        }
    }

    /// Fake download: extracts an in-memory tarball like the T3b tests do,
    /// after checking the synthetic entry the install flow built for it.
    fn fake_download(
        entry: &crate::lockfile::LockEntry,
        commit: &str,
        dest: &Path,
    ) -> Result<(), String> {
        if commit != "abc123" {
            return Err(format!("fake download got unexpected commit `{commit}`"));
        }
        if entry.skill_path != "skills/new-skill/SKILL.md" {
            return Err(format!(
                "fake download got unexpected skillPath `{}`",
                entry.skill_path
            ));
        }
        let tarball = tarball(&[
            (
                "top/skills/new-skill/SKILL.md",
                "---\nname: new-skill\ndescription: fresh\n---\n",
            ),
            ("top/skills/new-skill/extra.md", "extra\n"),
        ]);
        crate::apply::extract_skill_folder(tarball.as_slice(), "skills/new-skill/", dest)
            .map_err(|error| format!("fake download failed: {error}"))
    }

    /// Builds an in-memory `.tar.gz` with `files` under caller-chosen tops.
    fn tarball(files: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write as _;
        let mut tar_data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_data);
            for (path, content) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, path, content.as_bytes())
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar_data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn install_should_write_the_skill_folder_contents() {
        let dir = temp_dir("contents");
        let dest_root = dir.join("skills");
        let lock_path = dir.join(".skill-lock.json");
        std::fs::write(&lock_path, EMPTY_LOCK_FIXTURE).unwrap();

        let outcome = install_skill_with_download(
            &test_hit(),
            "skills/new-skill/",
            "abc123",
            &dest_root,
            &lock_path,
            fake_download,
        )
        .unwrap();
        let InstallOutcome::Installed { folder } = outcome else {
            panic!("expected a clean install, got {outcome:?}");
        };

        assert_eq!(
            std::fs::read_to_string(folder.join("SKILL.md")).unwrap(),
            "---\nname: new-skill\ndescription: fresh\n---\n"
        );
        cleanup(&dir);
    }

    #[test]
    fn install_should_record_source_commit_hash_and_dates_in_the_lock() {
        let dir = temp_dir("lock-fields");
        let dest_root = dir.join("skills");
        let lock_path = dir.join(".skill-lock.json");
        std::fs::write(&lock_path, EMPTY_LOCK_FIXTURE).unwrap();

        install_skill_with_download(
            &test_hit(),
            "skills/new-skill/",
            "abc123",
            &dest_root,
            &lock_path,
            fake_download,
        )
        .unwrap();

        let raw = std::fs::read_to_string(&lock_path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entry = &value["skills"]["new-skill"];
        assert_eq!(entry["source"].as_str(), Some("owner-a/repo-a"));
        assert_eq!(entry["commit"].as_str(), Some("abc123"));
        assert_eq!(
            entry["skillPath"].as_str(),
            Some("skills/new-skill/SKILL.md")
        );
        assert_eq!(entry["pluginName"].as_str(), Some("new-skill"));
        assert_eq!(
            entry["skillFolderHash"].as_str(),
            Some(
                crate::skillhash::skill_folder_hash(&dest_root.join("new-skill"))
                    .unwrap()
                    .as_str()
            ),
            "the lock hash must match the installed folder"
        );
        assert!(
            entry["installedAt"]
                .as_str()
                .is_some_and(|date| !date.is_empty())
                && entry["installedAt"] == entry["updatedAt"],
            "both dates are the install moment"
        );
        cleanup(&dir);
    }

    #[test]
    fn install_should_refuse_when_the_destination_folder_exists() {
        let dir = temp_dir("exists");
        let dest_root = dir.join("skills");
        std::fs::create_dir_all(dest_root.join("new-skill")).unwrap();
        let lock_path = dir.join(".skill-lock.json");
        std::fs::write(&lock_path, EMPTY_LOCK_FIXTURE).unwrap();
        // Any download attempt would be a bug: the folder is already there.
        let never = |_: &crate::lockfile::LockEntry, _: &str, _: &Path| -> Result<(), String> {
            Err("download must not run when the destination exists".to_owned())
        };

        let err = install_skill_with_download(
            &test_hit(),
            "skills/new-skill/",
            "abc123",
            &dest_root,
            &lock_path,
            never,
        )
        .unwrap_err();

        assert!(
            err.to_lowercase().contains("already exists"),
            "error should refuse the existing folder: {err}"
        );
        cleanup(&dir);
    }

    #[test]
    fn install_should_keep_the_folder_and_report_when_the_lock_write_fails() {
        let dir = temp_dir("no-lock");
        let dest_root = dir.join("skills");
        // No lock file at all: the files must still land, flagged as untracked.
        let lock_path = dir.join("missing-skill-lock.json");

        let outcome = install_skill_with_download(
            &test_hit(),
            "skills/new-skill/",
            "abc123",
            &dest_root,
            &lock_path,
            fake_download,
        )
        .unwrap();

        let InstallOutcome::InstalledWithoutLock { folder, reason, .. } = outcome else {
            panic!("expected InstalledWithoutLock, got {outcome:?}");
        };
        assert!(folder.join("SKILL.md").is_file());
        assert!(
            !reason.is_empty(),
            "the reason must tell the user what is missing"
        );
        cleanup(&dir);
    }

    #[test]
    fn retry_data_should_carry_source_commit_and_paths_for_a_failed_lock_write() {
        let dir = temp_dir("retry-carry");
        let dest_root = dir.join("skills");
        // No lock file at all: the folder still lands, flagged as untracked.
        let lock_path = dir.join("missing-skill-lock.json");

        let outcome = install_skill_with_download(
            &test_hit(),
            "skills/new-skill/",
            "abc123",
            &dest_root,
            &lock_path,
            fake_download,
        )
        .unwrap();

        // WHY: after InstalledWithoutLock there is no repair path, so the
        // outcome must carry everything `add_entry` needs for a retry.
        let InstallOutcome::InstalledWithoutLock {
            folder,
            reason: _,
            key,
            entry,
        } = outcome
        else {
            panic!("expected InstalledWithoutLock, got {outcome:?}");
        };
        assert_eq!(key, "new-skill");
        assert_eq!(entry.source, "owner-a/repo-a");
        assert_eq!(entry.source_type, "github");
        assert_eq!(entry.source_url, "https://github.com/owner-a/repo-a.git");
        assert_eq!(entry.commit, "abc123");
        assert_eq!(entry.skill_path, "skills/new-skill/SKILL.md");
        assert_eq!(entry.plugin_name, "new-skill");
        assert!(!entry.skill_folder_hash.is_empty());
        assert!(!entry.installed_at.is_empty());
        assert_eq!(entry.installed_at, entry.updated_at);
        assert!(folder.join("SKILL.md").is_file());
        cleanup(&dir);
    }

    #[test]
    fn retry_add_entry_should_track_the_skill_after_a_failed_lock_write() {
        let dir = temp_dir("retry-join");
        let dest_root = dir.join("skills");
        let bad_lock = dir.join("missing-skill-lock.json");
        let good_lock = dir.join(".skill-lock.json");
        std::fs::write(&good_lock, EMPTY_LOCK_FIXTURE).unwrap();

        let outcome = install_skill_with_download(
            &test_hit(),
            "skills/new-skill/",
            "abc123",
            &dest_root,
            &bad_lock,
            fake_download,
        )
        .unwrap();
        let InstallOutcome::InstalledWithoutLock { key, entry, .. } = outcome else {
            panic!("expected InstalledWithoutLock, got {outcome:?}");
        };

        // WHY: the retry is just `add_entry` with the carried data; it must
        // succeed into a valid lock and join the installed skill as tracked.
        crate::lockfile::add_entry(&good_lock, &key, *entry).unwrap();
        let lock = crate::lockfile::load_skill_lock(&good_lock)
            .unwrap()
            .unwrap();
        let mut roots = crate::skills::scan(std::slice::from_ref(&dest_root));
        // The scan root is a temp dir, not `.agents/skills`, so join it
        // manually the way `attach_lock` would for the real target root.
        for root in roots.iter_mut() {
            for skill in root.skills.iter_mut() {
                if skill.name == key {
                    skill.tracked = lock.skills.get(&key).cloned();
                }
            }
        }
        assert!(
            roots[0].skills.iter().any(|skill| skill.tracked.is_some()),
            "the retried entry must join the installed skill as tracked"
        );
        cleanup(&dir);
    }

    #[test]
    fn install_dir_name_should_use_the_last_prefix_segment_or_the_skill_id() {
        assert_eq!(
            install_dir_name("skills/new-skill/", "new-skill").unwrap(),
            "new-skill"
        );
        assert_eq!(
            install_dir_name("skills/cat/new-skill/", "new-skill").unwrap(),
            "new-skill"
        );
        assert_eq!(install_dir_name("", "root-skill").unwrap(), "root-skill");
    }

    #[test]
    fn install_dir_name_should_refuse_path_escape_segments() {
        for (prefix, skill_id) in [
            ("skills/../../evil/", "evil"),
            ("skills/evil/", "../evil"),
            ("", ".."),
            ("skills/ok/", "has space"),
            ("skills/ok/", "has/slash"),
        ] {
            let error = install_dir_name(prefix, skill_id).unwrap_err();
            assert!(
                error.contains("unsafe skill path segment"),
                "unexpected error for `{prefix}` + `{skill_id}`: {error}"
            );
        }
    }
}
