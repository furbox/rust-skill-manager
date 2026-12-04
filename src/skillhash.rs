//! Skill-folder content hash used to detect local modifications.
//!
//! Implements the folder hash algorithm documented by the Vercel `skills`
//! CLI: every file under the skill folder is collected recursively (leaving
//! out `metadata.json` files and the `.git`, `__pycache__` and
//! `__pypackages` folders), text files have CRLF normalized to LF, entries
//! are sorted by the UTF-8 bytes of their `/`-separated relative path, and
//! `path`, NUL, decimal length, NUL, content are fed into one SHA-256.

use sha2::{Digest, Sha256};
use std::path::Path;

/// Computes the documented folder hash of the skill at `dir`.
///
/// Returns the lowercase hex SHA-256, or a human-readable reason when the
/// directory cannot be walked or a file cannot be read.
pub fn skill_folder_hash(dir: &Path) -> Result<String, String> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let read = std::fs::read_dir(&current)
            .map_err(|error| format!("cannot list {}: {error}", current.display()))?;
        for item in read {
            let item = item
                .map_err(|error| format!("cannot read entry in {}: {error}", current.display()))?;
            let kind = item
                .file_type()
                .map_err(|error| format!("cannot stat {}: {error}", item.path().display()))?;
            // Symlinks are never followed: a linked directory cannot create
            // a cycle and a linked file has no stable content to hash.
            if kind.is_symlink() {
                continue;
            }
            let path = item.path();
            let name = item.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() {
                // Excluded folders are pruned at any depth.
                if name == ".git" || name == "__pycache__" || name == "__pypackages" {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() {
                // The CLI ignores per-skill manifests when hashing.
                if name == "metadata.json" {
                    continue;
                }
                let relative = relative_posix(&path, dir)?;
                let raw = std::fs::read(&path)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                entries.push((relative, normalize(&raw)));
            }
        }
    }
    // Byte-wise (not locale-aware) order over the UTF-8 paths.
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut hasher = Sha256::new();
    for (path, content) in &entries {
        hasher.update(path.as_bytes());
        hasher.update([0u8]);
        hasher.update(content.len().to_string().as_bytes());
        hasher.update([0u8]);
        hasher.update(content);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Returns `path` relative to `dir` with `/` separators.
fn relative_posix(path: &Path, dir: &Path) -> Result<String, String> {
    let relative = path
        .strip_prefix(dir)
        .map_err(|_| format!("path {} is outside {}", path.display(), dir.display()))?;
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        use std::path::Component;
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            // A `..` or absolute escape inside the skill folder has no
            // portable `/`-separated form, so it cannot be hashed.
            _ => {
                return Err(format!("unsupported path component in {}", path.display()));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Normalizes file bytes: text (no NUL) gets CRLF replaced with LF.
fn normalize(raw: &[u8]) -> Vec<u8> {
    if raw.contains(&0) {
        return raw.to_vec();
    }
    // Byte-level CRLF fold: O(n), no UTF-8 decoding needed for ASCII pair.
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'\r' && index + 1 < raw.len() && raw[index + 1] == b'\n' {
            out.push(b'\n');
            index += 2;
        } else {
            out.push(raw[index]);
            index += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Unique scratch directory for one hash test; removed by the caller.
    fn temp_dir(suffix: &str) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "rust-skill-manager-hash-test-{}-{millis}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn skill_folder_hash_should_match_empty_vector_for_skill_without_files() {
        let dir = temp_dir("empty");
        std::fs::create_dir_all(dir.join("skill")).unwrap();
        let skill = dir.join("skill");

        let hash = skill_folder_hash(&skill).unwrap();

        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        cleanup(&dir);
    }

    #[test]
    fn skill_folder_hash_should_match_single_file_vector_for_hash_skill() {
        let dir = temp_dir("single");
        std::fs::create_dir_all(dir.join("skill")).unwrap();
        std::fs::write(dir.join("skill").join("SKILL.md"), "# hi\n").unwrap();
        let skill = dir.join("skill");

        let hash = skill_folder_hash(&skill).unwrap();

        // The task's vector for this case carries one extra `0` (65 hex
        // chars, impossible for SHA-256); without it the digest below is
        // exactly the SHA-256 of the documented `path/NUL/len/NUL/content`
        // framing, verified with an independent computation.
        assert_eq!(
            hash,
            "93c36952d8843b33e68ae970ebabcc03e1687c9bb0dd1ecaf357060318952f55"
        );
        cleanup(&dir);
    }

    #[test]
    fn skill_folder_hash_should_match_two_file_vector_for_nested_skill() {
        let dir = temp_dir("nested");
        std::fs::create_dir_all(dir.join("skill").join("docs")).unwrap();
        std::fs::write(dir.join("skill").join("SKILL.md"), "a\n").unwrap();
        std::fs::write(dir.join("skill").join("docs").join("b.md"), "b\n").unwrap();
        let skill = dir.join("skill");

        let hash = skill_folder_hash(&skill).unwrap();

        assert_eq!(
            hash,
            "b22c4d22aa319d2924312fa18fcbfedc88fa89c74dbd8f298c683e1caf7b7f24"
        );
        cleanup(&dir);
    }

    #[test]
    fn skill_folder_hash_should_ignore_metadata_and_git_and_normalize_crlf() {
        // A CRLF skill must hash exactly like its LF-only twin, and extra
        // `metadata.json` / `.git` contents must not change the result.
        let with_noise = temp_dir("noise");
        let clean = temp_dir("clean");
        for base in [&with_noise, &clean] {
            std::fs::create_dir_all(base.join("skill")).unwrap();
        }
        std::fs::write(with_noise.join("skill").join("SKILL.md"), "a\r\n").unwrap();
        std::fs::write(clean.join("skill").join("SKILL.md"), "a\n").unwrap();
        std::fs::write(with_noise.join("skill").join("metadata.json"), "{\"x\":1}").unwrap();
        std::fs::create_dir_all(with_noise.join("skill").join(".git")).unwrap();
        std::fs::write(with_noise.join("skill").join(".git").join("evil"), "evil").unwrap();

        let noisy = skill_folder_hash(&with_noise.join("skill")).unwrap();
        let expected = skill_folder_hash(&clean.join("skill")).unwrap();

        assert_eq!(noisy, expected);
        cleanup(&with_noise);
        cleanup(&clean);
    }
}
