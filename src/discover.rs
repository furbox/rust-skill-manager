//! Discovery of installable skills via skills.sh and GitHub.
//!
//! Search results come from `GET https://skills.sh/api/search?q=` (shape
//! verified in L17: `{skills: [{id, source, skillId, name, installs}]}`).
//! The skill folder inside a source repo is located with the GitHub Trees
//! API and previewed through the raw `SKILL.md`; see [`resolve_skill_path`].

use std::time::Duration;

/// One skill from the skills.sh search API.
///
/// Unknown response keys are ignored so a newer API stays readable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// Search result id (`owner/repo/skill-id`).
    pub id: String,
    /// Source repository (`owner/repo`).
    pub source: String,
    /// Skill id within the source repository.
    pub skill_id: String,
    /// Human-readable skill name.
    pub name: String,
    /// Install count; missing in the response means 0.
    pub installs: u64,
}

/// Parses a skills.sh search response body into hits.
///
/// Tolerates a missing `installs` (defaults to 0) and ignores unknown
/// keys; errors name the failing field or context.
pub fn parse_search_response(json: &str) -> Result<Vec<SearchHit>, String> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| format!("cannot parse search response: {error}"))?;
    let skills = value
        .get("skills")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "unexpected search response: missing `skills` array".to_owned())?;
    let mut hits = Vec::with_capacity(skills.len());
    for (index, item) in skills.iter().enumerate() {
        // WHY: a closure names the missing field together with the entry
        // index, so the error points at the failing hit.
        let field = |name: &str| {
            item.get(name)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    format!("unexpected search response: entry {index} is missing `{name}`")
                })
        };
        hits.push(SearchHit {
            id: field("id")?.to_owned(),
            source: field("source")?.to_owned(),
            skill_id: field("skillId")?.to_owned(),
            name: field("name")?.to_owned(),
            installs: item
                .get("installs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        });
    }
    Ok(hits)
}

/// Percent-encodes a search query for the `?q=` parameter.
///
/// Unreserved characters pass through; everything else (including UTF-8
/// bytes) becomes `%XX`, so no query can break the request URL.
fn encode_query(query: &str) -> String {
    let mut encoded = String::with_capacity(query.len());
    for byte in query.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        ) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Client for the skills.sh search API.
///
/// Uses `ureq` with a 15 s timeout and a `User-Agent` identifying this app;
/// HTTP failures map to the same rate-limit messages as the update check.
pub struct SearchClient {
    agent: ureq::Agent,
}

impl SearchClient {
    /// Builds a client with a 15 s per-call timeout and a `User-Agent`
    /// header identifying this app and version.
    pub fn new() -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("rust-skill-manager/", env!("CARGO_PKG_VERSION")))
            .build();
        Self { agent }
    }

    /// Searches skills.sh for `query`.
    ///
    /// The query is URL-encoded before the request; the response body goes
    /// through [`parse_search_response`].
    pub fn search(&self, query: &str) -> Result<Vec<SearchHit>, String> {
        let url = format!("https://skills.sh/api/search?q={}", encode_query(query));
        let response = self.agent.get(&url).call().map_err(|error| match error {
            ureq::Error::Status(status, response) => {
                let remaining = response.header("x-ratelimit-remaining");
                let reset = response.header("x-ratelimit-reset");
                crate::updates::rate_limit_message(status, remaining, reset)
            }
            other => format!("request to {url} failed: {other}"),
        })?;
        let body = response
            .into_string()
            .map_err(|error| format!("request to {url} failed: {error}"))?;
        parse_search_response(&body)
    }
}

impl Default for SearchClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Outcome of [`resolve_candidates`]: one folder, or a same-depth tie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolveOutcome {
    /// Exactly one folder won (or the repo-root skill).
    Single(String),
    /// Several folders tied at the shallowest depth; the caller offers them.
    Ambiguous(Vec<String>),
}

/// Finds the skill folder for `skill_id` in a GitHub Trees API response.
///
/// Candidates are blob paths ending in `SKILL.md` whose parent directory
/// name matches `skill_id`; a `SKILL.md` at the repo root is always a
/// candidate (single-skill repos have no parent folder to match). The
/// shallowest match wins (`skills/<id>/` beats `skills/<cat>/<id>/`); a
/// same-depth tie is returned so the caller can offer the choice; with no
/// candidate the error suggests installing via a direct path instead.
/// Returns the dir prefix ending with `/`, or empty for a repo-root skill.
// The app resolves through `resolve_candidates` (it needs the tied
// folders, not just the error text); this stays as the string contract
// with its behavior pinned by the tests below.
#[cfg_attr(not(test), expect(dead_code))]
pub fn resolve_skill_path(tree_json: &str, skill_id: &str) -> Result<String, String> {
    match resolve_candidates(tree_json, skill_id)? {
        ResolveOutcome::Single(prefix) => Ok(prefix),
        ResolveOutcome::Ambiguous(candidates) => Err(format!(
            "multiple skill folders match `{skill_id}`: {}; select one to preview and install",
            candidates.join(", ")
        )),
    }
}

/// Structured form of [`resolve_skill_path`], kept so the UI can offer tied
/// folders as choices instead of only reporting them in an error string.
pub(crate) fn resolve_candidates(
    tree_json: &str,
    skill_id: &str,
) -> Result<ResolveOutcome, String> {
    let value: serde_json::Value = serde_json::from_str(tree_json)
        .map_err(|error| format!("cannot parse repository tree for `{skill_id}`: {error}"))?;
    let tree = value
        .get("tree")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            format!("unexpected repository tree for `{skill_id}`: missing `tree` array")
        })?;
    // (depth, dir prefix); depth 0 is the repo-root skill.
    let mut candidates: Vec<(usize, String)> = Vec::new();
    for item in tree {
        // Entries without a `type` predate nothing: GitHub always sends one,
        // so only an explicit non-blob (a subtree) is skipped.
        let is_blob = item
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|kind| kind == "blob");
        if !is_blob {
            continue;
        }
        let Some(path) = item.get("path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if path == "SKILL.md" {
            candidates.push((0, String::new()));
        } else if let Some(prefix) = path.strip_suffix("/SKILL.md") {
            // The skill folder is the direct parent of its SKILL.md.
            let folder = prefix.rsplit('/').next().unwrap_or(prefix);
            if folder == skill_id {
                candidates.push((prefix.split('/').count(), format!("{prefix}/")));
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    let Some(shallowest) = candidates.first().map(|(depth, _)| *depth) else {
        return Err(format!(
            "no SKILL.md for `{skill_id}` found in this repository; \
             install it via a direct path (`owner/repo/tree/<branch>/<path>`) instead"
        ));
    };
    let tied: Vec<String> = candidates
        .iter()
        .take_while(|(depth, _)| *depth == shallowest)
        .map(|(_, prefix)| prefix.clone())
        .collect();
    if tied.len() == 1 {
        Ok(ResolveOutcome::Single(
            tied.into_iter().next().unwrap_or_default(),
        ))
    } else {
        Ok(ResolveOutcome::Ambiguous(tied))
    }
}

/// GitHub access for one source repository: tree lookup and raw preview.
///
/// Transport and rate-limit handling reuse the update check's resolver
/// ([`crate::updates::GitHubResolver`]); only the URLs are new.
pub struct GithubRepo {
    resolver: crate::updates::GitHubResolver,
}

impl GithubRepo {
    /// Builds a repo client (same timeout and `User-Agent` as the check flow).
    pub fn new() -> Self {
        Self {
            resolver: crate::updates::GitHubResolver::new(),
        }
    }

    /// Default branch of `source` (`owner/repo`); reuses the check flow.
    pub fn default_branch(&self, source: &str) -> Result<String, String> {
        self.resolver.default_branch(source)
    }

    /// Fetches the recursive file tree of `branch` as raw JSON.
    pub fn skill_tree(&self, source: &str, branch: &str) -> Result<String, String> {
        self.resolver.get_text(&format!(
            "https://api.github.com/repos/{source}/git/trees/{branch}?recursive=1"
        ))
    }

    /// Fetches the raw `SKILL.md` under `dir_prefix` on `branch`.
    ///
    /// Returns the frontmatter description plus the file head truncated to
    /// ~2 KB. When the frontmatter cannot be parsed, the description is
    /// `"…"` and the raw head is still returned for the user to judge.
    pub fn fetch_skill_preview(
        &self,
        source: &str,
        branch: &str,
        dir_prefix: &str,
    ) -> Result<
        (
            String, /* description */
            String, /* SKILL.md head */
        ),
        String,
    > {
        let body = self.resolver.get_text(&format!(
            "https://raw.githubusercontent.com/{source}/{branch}/{dir_prefix}SKILL.md"
        ))?;
        // WHY: char-wise truncation keeps multi-byte text valid; the marker
        // tells the user the head was cut.
        const HEAD_CHARS: usize = 2048;
        let mut head = String::with_capacity(HEAD_CHARS.min(body.len()));
        let mut truncated = false;
        for (index, ch) in body.chars().enumerate() {
            if index >= HEAD_CHARS {
                truncated = true;
                break;
            }
            head.push(ch);
        }
        if truncated {
            head.push('…');
        }
        let description = crate::skills::parse_frontmatter(&body)
            .map(|frontmatter| frontmatter.description)
            .unwrap_or_else(|_| "…".to_owned());
        Ok((description, head))
    }
}

impl Default for GithubRepo {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two-hit search fixture; the second hit omits `installs`.
    const SEARCH_FIXTURE: &str = r#"{
        "query": "seo",
        "searchType": "fuzzy",
        "searchVersion": "algolia",
        "skills": [
            {
                "id": "owner-a/repo-a/skill-a",
                "source": "owner-a/repo-a",
                "skillId": "skill-a",
                "name": "Skill A",
                "installs": 42
            },
            {
                "id": "owner-b/repo-b/skill-b",
                "source": "owner-b/repo-b",
                "skillId": "skill-b",
                "name": "Skill B"
            }
        ],
        "count": 2
    }"#;

    /// Tree fixture: `skill-a` lives in two nested folders, the shallower one wins.
    const TREE_NESTED_FIXTURE: &str = r#"{
        "tree": [
            {"path": "README.md", "type": "blob"},
            {"path": "skills/skill-a/SKILL.md", "type": "blob"},
            {"path": "skills/category/skill-a/SKILL.md", "type": "blob"},
            {"path": "skills", "type": "tree"}
        ]
    }"#;

    /// Tree fixture: two same-depth folders share the skill name.
    const TREE_AMBIGUOUS_FIXTURE: &str = r#"{
        "tree": [
            {"path": "skills/area-one/skill-a/SKILL.md", "type": "blob"},
            {"path": "skills/area-two/skill-a/SKILL.md", "type": "blob"}
        ]
    }"#;

    /// Tree fixture: single-skill repo with `SKILL.md` at the root.
    const TREE_ROOT_FIXTURE: &str = r#"{
        "tree": [
            {"path": "SKILL.md", "type": "blob"},
            {"path": "docs/guide.md", "type": "blob"}
        ]
    }"#;

    #[test]
    fn parse_search_response_should_default_missing_installs_to_zero() {
        let hits = parse_search_response(SEARCH_FIXTURE).unwrap();

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].installs, 42);
        assert_eq!(hits[1].installs, 0);
    }

    #[test]
    fn parse_search_response_should_name_the_context_when_json_is_malformed() {
        let err = parse_search_response("{ not valid json").unwrap_err();

        assert!(
            err.contains("search response"),
            "error should name the failing context: {err}"
        );
    }

    #[test]
    fn resolve_skill_path_should_prefer_the_shallowest_matching_folder() {
        let prefix = resolve_skill_path(TREE_NESTED_FIXTURE, "skill-a").unwrap();

        assert_eq!(prefix, "skills/skill-a/");
    }

    #[test]
    fn resolve_skill_path_should_list_both_folders_when_depth_ties() {
        let err = resolve_skill_path(TREE_AMBIGUOUS_FIXTURE, "skill-a").unwrap_err();

        assert!(
            err.contains("skills/area-one/skill-a/") && err.contains("skills/area-two/skill-a/"),
            "error should list every tied folder: {err}"
        );
    }

    #[test]
    fn resolve_skill_path_should_return_empty_prefix_for_a_root_skill() {
        let prefix = resolve_skill_path(TREE_ROOT_FIXTURE, "anything").unwrap();

        assert_eq!(prefix, "");
    }

    #[test]
    fn resolve_skill_path_should_suggest_a_direct_path_when_nothing_matches() {
        let err = resolve_skill_path(TREE_NESTED_FIXTURE, "no-such-skill").unwrap_err();

        assert!(
            err.to_lowercase().contains("direct path"),
            "error should suggest a direct path: {err}"
        );
    }
}
