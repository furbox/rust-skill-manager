//! Download and atomic application of one skill update.
//!
//! The update arrives as a GitHub tarball at the new commit; only the skill
//! folder inside it is extracted, then it replaces the installed folder via
//! an atomic backup swap so a failed step can always roll back.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::lockfile::LockEntry;

/// Maximum total bytes extracted from one tarball (tar-slip/abuse guard).
pub const MAX_EXTRACT_BYTES: u64 = 100 * 1024 * 1024;
/// Maximum number of entries extracted from one tarball (abuse guard).
pub const MAX_ENTRY_COUNT: u64 = 5000;

/// Outcome of [`apply_update`]: where the previous folder went and the hash
/// of the folder now in place, so the caller can update the lock next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Sibling backup directory holding the previous skill folder.
    pub backup_path: PathBuf,
    /// Folder hash of the newly installed skill folder.
    pub folder_hash: String,
}

/// Downloads the skill folder at `commit` into `dest`.
///
/// `dest` must not exist; on any failure it is removed before returning.
pub fn download_skill_folder(entry: &LockEntry, commit: &str, dest: &Path) -> Result<(), String> {
    let prefix = folder_prefix(entry)?;
    let url = format!(
        "https://api.github.com/repos/{}/tarball/{commit}",
        entry.source
    );
    // WHY: 60 s (not 15 s like the JSON check) because a full repo tarball
    // takes longer than two small API responses.
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(60))
        .user_agent(concat!("rust-skill-manager/", env!("CARGO_PKG_VERSION")))
        .build();
    let response = agent
        .get(&url)
        .call()
        .map_err(|error| format!("cannot download update from {url}: {error}"))?;
    let reader = response.into_reader();
    extract_skill_folder(reader, &prefix, dest)
        .map_err(|error| format!("cannot download update from {url}: {error}"))
}

/// Extracts only `folder_prefix` from a tarball stream into `dest`.
///
/// `folder_prefix` is the skill folder inside the repo (e.g.
/// `skills/my-skill/`); the leading `<repo>-<sha>/` tarball component is
/// stripped first. Tar-slip entries (`..`, absolute paths) are rejected with
/// an error, non-regular entries are skipped, and `dest` is removed on any
/// failure. `dest` must contain `SKILL.md` afterwards. Extraction is
/// capped by [`MAX_EXTRACT_BYTES`] and [`MAX_ENTRY_COUNT`]; see
/// [`extract_skill_folder_with_limits`] for the enforced implementation.
pub fn extract_skill_folder<R: Read>(
    reader: R,
    folder_prefix: &str,
    dest: &Path,
) -> Result<(), String> {
    extract_skill_folder_with_limits(
        reader,
        folder_prefix,
        dest,
        MAX_EXTRACT_BYTES,
        MAX_ENTRY_COUNT,
    )
}

/// Extracts only `folder_prefix` from a tarball stream into `dest`, with
/// caller-chosen abuse caps.
///
/// Same contract as [`extract_skill_folder`], except the total extracted
/// bytes must stay at or below `max_bytes` and the kept entry count at or
/// below `max_entries`; exceeding either aborts with an error and removes
/// `dest`. [`extract_skill_folder`] calls this with [`MAX_EXTRACT_BYTES`]
/// and [`MAX_ENTRY_COUNT`]; tests pass small caps to prove enforcement
/// without building a 100 MiB / 5000-entry archive.
pub fn extract_skill_folder_with_limits<R: Read>(
    reader: R,
    folder_prefix: &str,
    dest: &Path,
    max_bytes: u64,
    max_entries: u64,
) -> Result<(), String> {
    // WHY: the caller treats `dest` as all-or-nothing, so a failed extract
    // removes it instead of leaving a partial folder behind.
    let extract = || -> Result<(), String> {
        std::fs::create_dir_all(dest)
            .map_err(|error| format!("cannot create {}: {error}", dest.display()))?;
        let decoder = flate2::read::GzDecoder::new(reader);
        let mut archive = tar::Archive::new(decoder);
        let entries = archive
            .entries()
            .map_err(|error| format!("cannot read tarball entries: {error}"))?;
        let mut kept: u64 = 0;
        let mut total_bytes: u64 = 0;
        for item in entries {
            let mut item = item.map_err(|error| format!("cannot read tarball entry: {error}"))?;
            let entry_path = item
                .path()
                .map_err(|error| format!("cannot read tarball entry path: {error}"))?
                .into_owned();
            let Some(relative) = strip_top_and_prefix(&entry_path, folder_prefix)? else {
                continue;
            };
            if relative.as_os_str().is_empty() {
                continue;
            }
            // Tar-slip guard: reject before touching disk.
            reject_unsafe(&relative)?;
            let out = dest.join(&relative);
            let kind = item.header().entry_type();
            if kind.is_dir() {
                std::fs::create_dir_all(&out)
                    .map_err(|error| format!("cannot create {}: {error}", out.display()))?;
                kept = kept.saturating_add(1);
                enforce_count(kept, max_entries)?;
                continue;
            }
            if !kind.is_file() {
                // Symlinks, devices and other specials are skipped: they
                // carry no skill content and links could escape `dest`.
                continue;
            }
            let size = item.header().size().unwrap_or(0);
            total_bytes = total_bytes.saturating_add(size);
            if total_bytes > max_bytes {
                return Err(format!(
                    "tarball exceeds {max_bytes} bytes, refusing to extract"
                ));
            }
            kept = kept.saturating_add(1);
            enforce_count(kept, max_entries)?;
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
            }
            let mut file = std::fs::File::create(&out)
                .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
            std::io::copy(&mut item, &mut file)
                .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
        }
        if !dest.join("SKILL.md").is_file() {
            return Err(format!("tarball has no SKILL.md under `{folder_prefix}`"));
        }
        Ok(())
    };
    if let Err(error) = extract() {
        let _ = std::fs::remove_dir_all(dest);
        return Err(error);
    }
    Ok(())
}

/// Strips the leading `<repo>-<sha>/` tarball component and then
/// `folder_prefix`; `Ok(None)` means the entry is outside the skill folder.
fn strip_top_and_prefix(entry_path: &Path, folder_prefix: &str) -> Result<Option<PathBuf>, String> {
    let text = entry_path.to_string_lossy().replace('\\', "/");
    // The tarball root is one generated directory; everything outside it
    // (or a bare root entry) is not skill content.
    let Some((_top, rest)) = text.split_once('/') else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Ok(None);
    }
    if let Some(stripped) = rest.strip_prefix(folder_prefix) {
        Ok(Some(PathBuf::from(stripped)))
    } else {
        // The skill folder entry itself (or an entry outside the skill
        // folder): nothing to extract, but not an error either.
        Ok(None)
    }
}

/// Rejects absolute paths and any `..` component before touching disk.
fn reject_unsafe(relative: &Path) -> Result<(), String> {
    if relative.is_absolute() {
        return Err(format!(
            "tarball entry `{}` is absolute, refusing to extract (tar-slip)",
            relative.display()
        ));
    }
    for component in relative.components() {
        match component {
            Component::ParentDir => {
                return Err(format!(
                    "tarball entry `{}` escapes the skill folder (..), refusing to extract (tar-slip)",
                    relative.display()
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "tarball entry `{}` is absolute, refusing to extract (tar-slip)",
                    relative.display()
                ));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(())
}

/// Enforces the entry-count extraction cap.
fn enforce_count(kept: u64, max_entries: u64) -> Result<(), String> {
    if kept > max_entries {
        return Err(format!(
            "tarball exceeds {max_entries} entries, refusing to extract"
        ));
    }
    Ok(())
}

/// Returns the skill folder prefix inside the repo (`skills/<name>/).
fn folder_prefix(entry: &LockEntry) -> Result<String, String> {
    entry
        .skill_path
        .strip_suffix("SKILL.md")
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "lock entry has an unexpected skillPath `{}` (want `.../SKILL.md`)",
                entry.skill_path
            )
        })
}

/// Milliseconds since the Unix epoch, for unique sibling names.
fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// Atomically swaps `incoming` into `current`'s place.
///
/// Renames `current` to a sibling backup, then `incoming` to `current`; when
/// the second rename fails the backup is renamed back and the error is
/// returned. Never deletes `current` before the new folder is in place.
pub fn replace_skill_dir(current: &Path, incoming: &Path) -> Result<PathBuf, String> {
    let parent = current
        .parent()
        .ok_or_else(|| format!("cannot back up {}: no parent directory", current.display()))?;
    let name = current
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("cannot back up {}: no folder name", current.display()))?;
    let backup = parent.join(format!(".{name}.backup-{}", unix_millis()));
    std::fs::rename(current, &backup).map_err(|error| {
        format!(
            "cannot move {} to {}: {error}",
            current.display(),
            backup.display()
        )
    })?;
    if let Err(error) = std::fs::rename(incoming, current) {
        // The new folder could not take its place: put the backup back so
        // the installed skill is untouched, then report the original error.
        let restore = std::fs::rename(&backup, current);
        if let Err(restore_error) = restore {
            return Err(format!(
                "cannot move {} into place: {error}; rollback of {} also failed: {restore_error}",
                incoming.display(),
                backup.display()
            ));
        }
        return Err(format!(
            "cannot move {} into place: {error}",
            incoming.display()
        ));
    }
    Ok(backup)
}

/// Downloads `latest_commit` and swaps it into `skill_dir`.
///
/// Returns the backup path plus the new folder hash. The folder hash is
/// computed on the downloaded incoming folder *before* the swap (the hash
/// is content-based, so it equals the hash after the rename); a hash
/// failure therefore leaves the current folder untouched, removes the
/// incoming folder and returns `Err`. The caller must next update the lock
/// ([`crate::lockfile::update_entry`]) and only then call
/// [`commit_backup_removal`]; on any later failure call [`rollback`].
pub fn apply_update(
    entry: &LockEntry,
    latest_commit: &str,
    skill_dir: &Path,
) -> Result<ApplyOutcome, String> {
    let parent = skill_dir
        .parent()
        .ok_or_else(|| format!("cannot update {}: no parent directory", skill_dir.display()))?;
    let name = skill_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("cannot update {}: no folder name", skill_dir.display()))?;
    let incoming = parent.join(format!(".{name}.incoming-{}", unix_millis()));
    // A stale incoming from a crashed run must not mix with fresh content.
    let _ = std::fs::remove_dir_all(&incoming);
    download_skill_folder(entry, latest_commit, &incoming)?;
    apply_staged_update(&incoming, skill_dir, crate::skillhash::skill_folder_hash)
}

/// Hashes a downloaded `incoming` folder and swaps it into `skill_dir`.
///
/// The hash runs before the swap so a hash failure cannot leave disk and
/// lock inconsistent (see [`apply_update`]). Takes the hash function as a
/// parameter so tests can stub a hashing failure without an unreadable
/// folder; production passes [`crate::skillhash::skill_folder_hash`].
fn apply_staged_update(
    incoming: &Path,
    skill_dir: &Path,
    hash_folder: impl FnOnce(&Path) -> Result<String, String>,
) -> Result<ApplyOutcome, String> {
    let folder_hash = hash_folder(incoming).map_err(|error| {
        // The current folder was never touched: drop the failed download.
        let _ = std::fs::remove_dir_all(incoming);
        format!("cannot hash {}: {error}", incoming.display())
    })?;
    let backup = replace_skill_dir(skill_dir, incoming)?;
    Ok(ApplyOutcome {
        backup_path: backup,
        folder_hash,
    })
}

/// Removes the backup after the lock update succeeded. Idempotent: a
/// missing backup is success.
pub fn commit_backup_removal(backup: &Path) -> Result<(), String> {
    if !backup.exists() {
        return Ok(());
    }
    // Symlink guard: a backup must be a real directory, never a link.
    if let Ok(kind) = std::fs::symlink_metadata(backup).map(|m| m.file_type())
        && kind.is_symlink()
    {
        return Err(format!(
            "refusing to remove backup {}: not a directory",
            backup.display()
        ));
    }
    std::fs::remove_dir_all(backup)
        .map_err(|error| format!("cannot remove backup {}: {error}", backup.display()))
}

/// Restores the previous folder after a failed apply or lock update.
///
/// Removes a partial `skill_dir` when present, then renames `backup` back
/// into its place.
pub fn rollback(backup: &Path, skill_dir: &Path) -> Result<(), String> {
    if skill_dir.exists() {
        std::fs::remove_dir_all(skill_dir).map_err(|error| {
            format!(
                "cannot clear partial update at {}: {error}",
                skill_dir.display()
            )
        })?;
    }
    std::fs::rename(backup, skill_dir).map_err(|error| {
        format!(
            "cannot restore backup {} to {}: {error}",
            backup.display(),
            skill_dir.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Network test, run on purpose with
    /// `cargo test --profile dev-lowmem -j 1 -- --ignored live_download`:
    /// exercises the real GitHub tarball download and extraction at a known
    /// commit, into a scratch directory only (never the user's skill folders).
    #[test]
    #[ignore = "needs network access to api.github.com"]
    fn live_download_should_fetch_a_real_skill_folder_at_a_known_commit() {
        let entry = crate::lockfile::LockEntry {
            source: "apollographql/skills".to_owned(),
            source_type: "github".to_owned(),
            source_url: "https://github.com/apollographql/skills.git".to_owned(),
            commit: "02e1fc572a830921a7109d34b566289d05117389".to_owned(),
            skill_path: "skills/rust-best-practices/SKILL.md".to_owned(),
            skill_folder_hash: String::new(),
            installed_at: String::new(),
            updated_at: String::new(),
        };
        let dest = temp_dir("live-download");

        download_skill_folder(&entry, &entry.commit, &dest)
            .expect("real tarball download and extraction succeed");

        assert!(
            dest.join("SKILL.md").is_file(),
            "SKILL.md must be extracted into {}",
            dest.display()
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    /// Unique scratch directory for one apply test; removed by the caller.
    fn temp_dir(suffix: &str) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "rust-skill-manager-apply-test-{}-{millis}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    /// Builds an in-memory `.tar.gz` with `files` under `top/`.
    fn tar_gz(top: &str, files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar_data = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_data);
            for (rel, content) in files {
                let path = format!("{top}/{rel}");
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, &path, content.as_bytes())
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        use std::io::Write as _;
        encoder.write_all(&tar_data).unwrap();
        encoder.finish().unwrap()
    }

    /// Builds an in-memory `.tar.gz` from raw ustar blocks, without any
    /// path validation, so hostile entries (`..`, absolute paths) can be
    /// crafted exactly as a malicious tarball would carry them.
    fn tar_gz_raw(files: &[(&str, &[u8])]) -> Vec<u8> {
        fn block(path: &str, content: &[u8], out: &mut Vec<u8>) {
            let mut header = [0u8; 512];
            let name = path.as_bytes();
            header[..name.len()].copy_from_slice(name);
            header[100..108].copy_from_slice(b"0000644\0");
            let size = format!("{:011o}\0", content.len());
            header[124..136].copy_from_slice(size.as_bytes());
            header[156] = b'0';
            header[257..262].copy_from_slice(b"ustar");
            header[263..265].copy_from_slice(b"00");
            // The checksum covers the header with the checksum field blank.
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|&byte| byte as u32).sum();
            let rendered = format!("{sum:06o}\0 ");
            header[148..156].copy_from_slice(rendered.as_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(content);
            out.extend(std::iter::repeat_n(0u8, (512 - content.len() % 512) % 512));
        }
        let mut tar_data = Vec::new();
        for (path, content) in files {
            block(path, content, &mut tar_data);
        }
        tar_data.extend(std::iter::repeat_n(0u8, 1024));
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        use std::io::Write as _;
        encoder.write_all(&tar_data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn extract_skill_folder_should_keep_only_skill_folder_with_relative_paths() {
        let dir = temp_dir("keep");
        let dest = dir.join("dest");
        let archive = tar_gz(
            "repo-abc",
            &[
                ("skills/my-skill/SKILL.md", "# hi\n"),
                ("skills/my-skill/docs/b.md", "b\n"),
                ("other/file.txt", "ignore me\n"),
            ],
        );

        extract_skill_folder(archive.as_slice(), "skills/my-skill/", &dest).unwrap();

        assert!(dest.join("SKILL.md").is_file());
        assert!(dest.join("docs").join("b.md").is_file());
        assert!(!dest.join("other").exists());
        cleanup(&dir);
    }

    #[test]
    fn extract_skill_folder_should_reject_parent_dir_entry_with_error() {
        let dir = temp_dir("slip");
        let dest = dir.join("dest");
        // `tar::Builder` refuses `..` paths at build time, so the hostile
        // entry is crafted as raw ustar blocks (512-byte header + data).
        let archive = tar_gz_raw(&[
            ("repo-abc/skills/my-skill/SKILL.md", b"# hi\n".as_slice()),
            (
                "repo-abc/skills/my-skill/../../evil.txt",
                b"evil\n".as_slice(),
            ),
        ]);

        let err = extract_skill_folder(archive.as_slice(), "skills/my-skill/", &dest).unwrap_err();

        assert!(
            err.to_lowercase().contains("..") || err.to_lowercase().contains("slip"),
            "error should name the traversal: {err}"
        );
        assert!(!dest.exists(), "failed extraction must remove dest");
        cleanup(&dir);
    }

    #[test]
    fn extract_skill_folder_should_fail_when_skill_md_is_missing() {
        let dir = temp_dir("noskillmd");
        let dest = dir.join("dest");
        let archive = tar_gz("repo-abc", &[("skills/my-skill/notes.txt", "x\n")]);

        let err = extract_skill_folder(archive.as_slice(), "skills/my-skill/", &dest).unwrap_err();

        assert!(
            err.contains("SKILL.md"),
            "error should mention SKILL.md: {err}"
        );
        cleanup(&dir);
    }

    #[test]
    fn replace_skill_dir_should_swap_incoming_and_keep_backup() {
        let dir = temp_dir("swap");
        let current = dir.join("my-skill");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("old.txt"), "old").unwrap();
        std::fs::create_dir_all(&incoming).unwrap();
        std::fs::write(incoming.join("SKILL.md"), "new").unwrap();

        let backup = replace_skill_dir(&current, &incoming).unwrap();

        assert!(current.join("SKILL.md").is_file());
        assert!(backup.join("old.txt").is_file());
        assert!(!incoming.exists());
        cleanup(&dir);
    }

    #[test]
    fn rollback_should_restore_previous_folder_contents() {
        let dir = temp_dir("rollback");
        let current = dir.join("my-skill");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("old.txt"), "old").unwrap();
        std::fs::create_dir_all(&incoming).unwrap();
        std::fs::write(incoming.join("SKILL.md"), "new").unwrap();

        let backup = replace_skill_dir(&current, &incoming).unwrap();
        rollback(&backup, &current).unwrap();

        assert!(current.join("old.txt").is_file());
        assert!(!backup.exists());
        cleanup(&dir);
    }

    #[test]
    fn extract_skill_folder_should_reject_more_entries_than_the_limit() {
        let dir = temp_dir("cap-count");
        let dest = dir.join("dest");
        // Five kept entries against a limit of three: the fourth kept
        // entry must abort the extraction.
        let archive = tar_gz(
            "repo-abc",
            &[
                ("skills/my-skill/SKILL.md", "# hi\n"),
                ("skills/my-skill/a.md", "a\n"),
                ("skills/my-skill/b.md", "b\n"),
                ("skills/my-skill/c.md", "c\n"),
                ("skills/my-skill/d.md", "d\n"),
            ],
        );

        let err = extract_skill_folder_with_limits(
            archive.as_slice(),
            "skills/my-skill/",
            &dest,
            u64::MAX,
            3,
        )
        .unwrap_err();

        assert!(
            err.contains("entries"),
            "error should name the entry cap: {err}"
        );
        assert!(!dest.exists(), "failed extraction must remove dest");
        cleanup(&dir);
    }

    #[test]
    fn extract_skill_folder_should_reject_total_size_above_the_limit() {
        let dir = temp_dir("cap-bytes");
        let dest = dir.join("dest");
        // Two 6-byte files against a 10-byte limit: the declared header
        // sizes alone exceed the cap before any content is read.
        let archive = tar_gz(
            "repo-abc",
            &[
                ("skills/my-skill/SKILL.md", "123456"),
                ("skills/my-skill/b.md", "123456"),
            ],
        );

        let err = extract_skill_folder_with_limits(
            archive.as_slice(),
            "skills/my-skill/",
            &dest,
            10,
            u64::MAX,
        )
        .unwrap_err();

        assert!(
            err.contains("bytes"),
            "error should name the byte cap: {err}"
        );
        assert!(!dest.exists(), "failed extraction must remove dest");
        cleanup(&dir);
    }

    #[test]
    fn staged_update_should_leave_current_untouched_when_hashing_fails() {
        let dir = temp_dir("hash-fail");
        let current = dir.join("my-skill");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("old.txt"), "old").unwrap();
        std::fs::create_dir_all(&incoming).unwrap();
        std::fs::write(incoming.join("SKILL.md"), "new").unwrap();

        // The stub stands in for an unreadable incoming folder: hashing
        // must fail before any swap touches `current`.
        let err = apply_staged_update(&incoming, &current, |_| Err("boom".to_owned())).unwrap_err();

        assert!(
            err.contains("boom"),
            "error should carry the hash reason: {err}"
        );
        assert!(
            current.join("old.txt").is_file(),
            "a hash failure must leave the current folder untouched"
        );
        assert!(!incoming.exists(), "a hash failure must remove incoming");
        cleanup(&dir);
    }

    #[test]
    fn staged_update_should_swap_after_a_successful_hash() {
        let dir = temp_dir("hash-ok");
        let current = dir.join("my-skill");
        let incoming = dir.join("incoming");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("old.txt"), "old").unwrap();
        std::fs::create_dir_all(&incoming).unwrap();
        std::fs::write(incoming.join("SKILL.md"), "new\n").unwrap();

        let outcome =
            apply_staged_update(&incoming, &current, crate::skillhash::skill_folder_hash).unwrap();

        assert!(current.join("SKILL.md").is_file());
        assert!(outcome.backup_path.join("old.txt").is_file());
        assert_eq!(
            outcome.folder_hash,
            crate::skillhash::skill_folder_hash(&current).unwrap()
        );
        cleanup(&dir);
    }
}
