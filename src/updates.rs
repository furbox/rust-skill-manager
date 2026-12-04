//! Update checks for lock-tracked skills (check only, read-only).
//!
//! Compares each tracked skill's lock commit with its source repository's
//! default-branch head via the GitHub REST API, on a background thread (see
//! the app layer). No downloads, no writes to disk. Skills without a lock
//! entry have no known source and are reported as [`UpdateStatus::Untracked`].

use std::path::PathBuf;
use std::time::Duration;

use crate::skills::InstalledSkill;

/// Current update state of one installed skill; never persisted.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateStatus {
    /// No check has run yet in this session.
    NotChecked,
    /// A background check is running.
    Checking,
    /// The installed commit matches the upstream head.
    UpToDate,
    /// An update download/apply is running for this skill.
    Applying,
    /// An update was downloaded and applied; carries the new commit.
    Applied {
        /// Commit the skill was advanced to.
        commit: String,
    },
    /// The upstream head moved past the installed commit.
    UpdateAvailable {
        /// Full upstream head SHA the skill could advance to.
        latest_commit: String,
    },
    /// The skill has no lock entry, so there is nothing to compare against.
    Untracked,
    /// The check failed; carries the human-readable reason.
    Failed(String),
}

/// Resolves the upstream head commit of a source repository.
///
/// Takes `&str` (not `&LockEntry`) so tests can substitute a fake without
/// network access; object-safe so it is usable as `&dyn HeadResolver`.
pub trait HeadResolver {
    /// Returns the full head SHA for `source` (`owner/repo`), or a
    /// human-readable reason when it cannot be determined.
    fn head_commit(&self, source: &str) -> Result<String, String>;
}

/// Compares the installed lock commit with the upstream head commit.
///
/// Equal SHAs mean up to date; anything else offers the head as the
/// commit the skill could advance to.
pub fn compare_commits(installed: &str, head: &str) -> UpdateStatus {
    if installed == head {
        UpdateStatus::UpToDate
    } else {
        UpdateStatus::UpdateAvailable {
            latest_commit: head.to_owned(),
        }
    }
}

/// Formats a Unix reset timestamp as UTC `HH:MM`.
///
/// Pure day-clock arithmetic (`rem_euclid` keeps negative inputs in range),
/// so the rate-limit message stays testable without a date library.
pub fn format_reset_utc(reset_unix: i64) -> String {
    let day_secs = reset_unix.rem_euclid(86_400);
    format!("{:02}:{:02}", day_secs / 3600, (day_secs % 3600) / 60)
}

/// Builds the reset-aware reason for a GitHub API HTTP failure.
///
/// When the server answers 403/429 with an `x-ratelimit-reset` header (Unix
/// seconds), the reset time is included so the user knows when to retry;
/// every other case delegates to [`http_error_message`], so the plain
/// retry message is kept when the header is absent.
pub fn rate_limit_message(
    status: u16,
    rate_remaining: Option<&str>,
    rate_reset: Option<&str>,
) -> String {
    match status {
        403 | 429 => match rate_reset.and_then(|raw| raw.parse::<i64>().ok()) {
            Some(reset) => {
                format!(
                    "GitHub API rate limit reached, resets at {} UTC",
                    format_reset_utc(reset)
                )
            }
            None => http_error_message(status, rate_remaining),
        },
        _ => http_error_message(status, rate_remaining),
    }
}

/// Maps a GitHub API HTTP failure to a human-readable reason.
///
/// `rate_remaining` is the `x-ratelimit-remaining` response header when the
/// server sent one; a zero there corroborates quota exhaustion on 403/429.
pub fn http_error_message(status: u16, rate_remaining: Option<&str>) -> String {
    match (status, rate_remaining) {
        (404, _) => "repository not found".to_owned(),
        // A zero `x-ratelimit-remaining` header corroborates quota
        // exhaustion; other values on these statuses still indicate
        // throttling from the GitHub API, so the cause stays the same.
        (403 | 429, _) => "GitHub API rate limit reached, retry later".to_owned(),
        (other, _) => format!("GitHub API request failed (HTTP {other})"),
    }
}

/// Checks one skill against its upstream head via `resolver`.
///
/// Only lock entries with `source_type == "github"` are checked; other
/// source kinds cannot be resolved here and report [`UpdateStatus::Failed`].
/// Skills without a lock entry report [`UpdateStatus::Untracked`] without
/// touching the resolver, so this runs without network in tests.
pub fn check_one(skill: &InstalledSkill, resolver: &dyn HeadResolver) -> UpdateStatus {
    match skill.tracked.as_ref() {
        None => UpdateStatus::Untracked,
        Some(entry) if entry.source_type != "github" => UpdateStatus::Failed(format!(
            "unsupported source type `{}` for `{}`",
            entry.source_type, entry.source
        )),
        Some(entry) => match resolver.head_commit(&entry.source) {
            Ok(head) => compare_commits(&entry.commit, &head),
            Err(reason) => UpdateStatus::Failed(reason),
        },
    }
}

/// Checks every skill against its upstream head via `resolver`.
///
/// Delegates each skill to [`check_one`]; results are keyed by the skill
/// directory, not by name: a name duplicated across roots keeps one result
/// per copy, so the tracked copy's result is never overwritten by the
/// untracked one.
// WHY: the app checks one skill at a time now, so only the tests call this;
// it stays as the batch contract with its behavior pinned by those tests.
// The expectation applies outside `test` only: under `cargo test` the tests
// above use it, which would unfulfill a plain `#[expect]`.
#[cfg_attr(not(test), expect(dead_code))]
pub fn check_all(
    skills: &[InstalledSkill],
    resolver: &dyn HeadResolver,
) -> Vec<(PathBuf /* skill directory */, UpdateStatus)> {
    skills
        .iter()
        .map(|skill| (skill.path.clone(), check_one(skill, resolver)))
        .collect()
}

/// GitHub REST resolver: default branch first, then that branch's head.
///
/// Uses `ureq` 2.x with a 15 s timeout per call and a `User-Agent` header
/// (GitHub requires one). Transport failures surface the underlying error.
pub struct GitHubResolver {
    agent: ureq::Agent,
}

impl GitHubResolver {
    /// Builds a resolver with a 15 s per-call timeout and a `User-Agent`
    /// header identifying this app and version.
    pub fn new() -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("rust-skill-manager/", env!("CARGO_PKG_VERSION")))
            .build();
        Self { agent }
    }
}

impl Default for GitHubResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadResolver for GitHubResolver {
    fn head_commit(&self, source: &str) -> Result<String, String> {
        let branch = self.default_branch(source)?;
        let tip: serde_json::Value = self.get_json(&format!(
            "https://api.github.com/repos/{source}/commits/{branch}"
        ))?;
        tip.get("sha")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                format!(
                    "unexpected GitHub API response for repository {source}: missing commit sha"
                )
            })
    }
}

impl GitHubResolver {
    /// Returns the default branch of `source` (`owner/repo`).
    ///
    /// Shared with the discover flow ([`crate::discover`]) so the repo API
    /// response handling is not duplicated there.
    pub(crate) fn default_branch(&self, source: &str) -> Result<String, String> {
        let repo: serde_json::Value =
            self.get_json(&format!("https://api.github.com/repos/{source}"))?;
        repo.get("default_branch")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                format!(
                    "unexpected GitHub API response for repository {source}: missing default_branch"
                )
            })
    }

    /// GETs `url` and returns the body text, mapping HTTP and transport
    /// failures to readable reasons (see [`http_error_message`]).
    ///
    /// Shared with the discover flow ([`crate::discover`]) for the Trees
    /// API and raw `SKILL.md` fetches, so rate-limit handling stays uniform.
    pub(crate) fn get_text(&self, url: &str) -> Result<String, String> {
        let response = self.agent.get(url).call().map_err(|error| match error {
            ureq::Error::Status(status, response) => {
                // `header` borrows the error-owned response; the message
                // outlives it because `rate_limit_message` returns owned text.
                let remaining = response.header("x-ratelimit-remaining");
                let reset = response.header("x-ratelimit-reset");
                rate_limit_message(status, remaining, reset)
            }
            other => format!("request to {url} failed: {other}"),
        })?;
        response
            .into_string()
            .map_err(|error| format!("request to {url} failed: {error}"))
    }

    // GETs `url` and parses the body as JSON via [`get_text`][Self::get_text].
    fn get_json(&self, url: &str) -> Result<serde_json::Value, String> {
        self.get_text(url).and_then(|body| {
            serde_json::from_str(&body)
                .map_err(|error| format!("unexpected GitHub API response for {url}: {error}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lockfile::LockEntry;

    /// Fake resolver with one canned outcome; never touches the network.
    struct FakeResolver {
        result: Result<String, String>,
    }

    impl HeadResolver for FakeResolver {
        fn head_commit(&self, _source: &str) -> Result<String, String> {
            self.result.clone()
        }
    }

    fn github_entry(commit: &str) -> LockEntry {
        LockEntry {
            source: "owner/repo".to_owned(),
            source_type: "github".to_owned(),
            source_url: "https://github.com/owner/repo.git".to_owned(),
            commit: commit.to_owned(),
            skill_path: "skills/x/SKILL.md".to_owned(),
            skill_folder_hash: "hash".to_owned(),
            installed_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-02-01T00:00:00Z".to_owned(),
        }
    }

    fn tracked_skill(name: &str, commit: &str) -> InstalledSkill {
        InstalledSkill {
            name: name.to_owned(),
            description: "test skill".to_owned(),
            root_label: "test".to_owned(),
            root_path: std::path::PathBuf::from("/test-home/.agents/skills"),
            path: std::path::PathBuf::from("/test-home/.agents/skills").join(name),
            file_count: 1,
            total_bytes: 10,
            modified: std::time::SystemTime::UNIX_EPOCH,
            valid: true,
            invalid_reason: None,
            author: None,
            version: None,
            tracked: Some(github_entry(commit)),
        }
    }

    fn untracked_skill(name: &str) -> InstalledSkill {
        let mut skill = tracked_skill(name, "aaa");
        skill.tracked = None;
        skill
    }

    #[test]
    fn check_one_should_report_up_to_date_when_head_matches_lock() {
        let skill = tracked_skill("skill-a", "aaa");
        let resolver = FakeResolver {
            result: Ok("aaa".to_owned()),
        };

        let status = check_one(&skill, &resolver);

        assert_eq!(status, UpdateStatus::UpToDate);
    }

    #[test]
    fn check_one_should_report_untracked_without_consulting_resolver() {
        let skill = untracked_skill("skill-a");
        // Any resolver use would surface this sentinel as a failure.
        let resolver = FakeResolver {
            result: Err("must not be called".to_owned()),
        };

        let status = check_one(&skill, &resolver);

        assert_eq!(status, UpdateStatus::Untracked);
    }

    #[test]
    fn format_reset_utc_should_report_midnight_for_epoch_zero() {
        assert_eq!(format_reset_utc(0), "00:00");
    }

    #[test]
    fn rate_limit_message_should_include_reset_time_when_headers_present() {
        let expected = format_reset_utc(1_700_000_000);

        let message = rate_limit_message(403, Some("0"), Some("1700000000"));

        assert!(
            message.to_lowercase().contains("rate limit"),
            "message should name the rate limit: {message}"
        );
        assert!(
            message.contains(&expected),
            "message should contain reset time {expected}: {message}"
        );
    }

    #[test]
    fn rate_limit_message_should_keep_plain_text_when_headers_absent() {
        let message = rate_limit_message(403, None, None);

        assert_eq!(message, "GitHub API rate limit reached, retry later");
    }

    #[test]
    fn compare_commits_should_report_up_to_date_when_shas_match() {
        let status = compare_commits("abc123", "abc123");

        assert_eq!(status, UpdateStatus::UpToDate);
    }

    #[test]
    fn compare_commits_should_offer_head_when_shas_differ() {
        let status = compare_commits("aaa", "bbb");

        assert_eq!(
            status,
            UpdateStatus::UpdateAvailable {
                latest_commit: "bbb".to_owned()
            }
        );
    }

    #[test]
    fn http_error_message_should_report_rate_limit_when_forbidden_with_zero_remaining() {
        let message = http_error_message(403, Some("0"));

        assert_eq!(message, "GitHub API rate limit reached, retry later");
    }

    #[test]
    fn http_error_message_should_report_not_found_for_unknown_repository() {
        let message = http_error_message(404, None);

        assert_eq!(message, "repository not found");
    }

    #[test]
    fn check_all_should_report_up_to_date_when_head_matches_lock() {
        let skills = [tracked_skill("skill-a", "aaa")];
        let resolver = FakeResolver {
            result: Ok("aaa".to_owned()),
        };

        let statuses = check_all(&skills, &resolver);

        assert_eq!(statuses, [(skills[0].path.clone(), UpdateStatus::UpToDate)]);
    }

    #[test]
    fn check_all_should_offer_head_when_upstream_moved() {
        let skills = [tracked_skill("skill-a", "aaa")];
        let resolver = FakeResolver {
            result: Ok("bbb".to_owned()),
        };

        let statuses = check_all(&skills, &resolver);

        assert_eq!(
            statuses,
            [(
                skills[0].path.clone(),
                UpdateStatus::UpdateAvailable {
                    latest_commit: "bbb".to_owned()
                }
            )]
        );
    }

    #[test]
    fn check_all_should_report_failure_when_resolver_errors() {
        let skills = [tracked_skill("skill-a", "aaa")];
        let resolver = FakeResolver {
            result: Err("boom".to_owned()),
        };

        let statuses = check_all(&skills, &resolver);

        assert_eq!(
            statuses,
            [(
                skills[0].path.clone(),
                UpdateStatus::Failed("boom".to_owned())
            )]
        );
    }

    #[test]
    fn check_all_should_report_untracked_without_consulting_resolver() {
        let skills = [untracked_skill("skill-a")];
        // Any resolver use would surface this sentinel as a failure.
        let resolver = FakeResolver {
            result: Err("must not be called".to_owned()),
        };

        let statuses = check_all(&skills, &resolver);

        assert_eq!(
            statuses,
            [(skills[0].path.clone(), UpdateStatus::Untracked)]
        );
    }

    #[test]
    fn check_all_should_keep_one_result_per_copy_of_a_duplicated_name() {
        let mut untracked = untracked_skill("skill-a");
        untracked.path = PathBuf::from("/test-home/.pi/agent/skills/skill-a");
        let skills = [tracked_skill("skill-a", "aaa"), untracked];
        let resolver = FakeResolver {
            result: Ok("aaa".to_owned()),
        };
        let statuses: std::collections::HashMap<PathBuf, UpdateStatus> =
            check_all(&skills, &resolver).into_iter().collect();

        assert_eq!(statuses[&skills[0].path], UpdateStatus::UpToDate);
        assert_eq!(statuses[&skills[1].path], UpdateStatus::Untracked);
    }

    #[test]
    fn check_all_should_reject_non_github_source_without_consulting_resolver() {
        let mut skill = tracked_skill("skill-a", "aaa");
        // `tracked` is `Some`; only the mutation below matters.
        if let Some(entry) = skill.tracked.as_mut() {
            entry.source_type = "gitlab".to_owned();
        }
        let skills = [skill];
        let resolver = FakeResolver {
            result: Err("must not be called".to_owned()),
        };

        let statuses = check_all(&skills, &resolver);

        assert!(
            matches!(&statuses[..], [(path, UpdateStatus::Failed(reason))]
                if *path == skills[0].path && reason.contains("unsupported source type")),
            "non-github source should fail without resolver use: {statuses:?}"
        );
    }
}
