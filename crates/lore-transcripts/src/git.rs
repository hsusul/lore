//! Repository identity and historical checkout evidence from native sessions.

/// Normalize a git remote URL to a canonical, credential-free `host[:port]/path`
/// form suitable for identity matching and safe storage.
///
/// - Credentials (`user[:secret]@`) are removed — they are never stored.
/// - `scheme://`, scp-like (`git@host:path`), and bare `host/path` forms all
///   normalize to the same shape.
/// - The host is lowercased; a default git port (22/80/443/9418) is dropped; a
///   trailing `.git` and surrounding slashes are removed. The path is preserved
///   as-is (it may be case-sensitive on some forges).
///
/// Returns `None` for empty/whitespace input. Credentials never appear in the
/// output for any input.
#[must_use]
pub fn normalize_remote_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
    {
        return None;
    }

    let (authority, path) = if let Some(scheme_end) = raw.find("://") {
        // scheme://[userinfo@]host[:port]/path
        split_authority_path(&raw[scheme_end + 3..])
    } else if let Some(colon) = {
        let after_at = raw.rfind('@').map_or(0, |at| at + 1);
        raw.get(after_at..).and_then(|tail| {
            tail.find(':').and_then(|rel| {
                let host_candidate = tail.get(..rel)?;
                (!host_candidate.is_empty() && !host_candidate.contains('/'))
                    .then_some(after_at + rel)
            })
        })
    } {
        // scp-like: [userinfo@]host:path (no scheme, path after the host colon)
        (&raw[..colon], trim_slashes(&raw[colon + 1..]))
    } else {
        // bare host/path
        split_authority_path(raw)
    };

    let host = canonical_host(strip_userinfo(authority));
    if host.is_empty() {
        return None;
    }
    let path = clean_path(path);
    if path.is_empty() {
        Some(host)
    } else {
        Some(format!("{host}/{path}"))
    }
}

/// Split `host[/path]` at the first `/`.
fn split_authority_path(s: &str) -> (&str, &str) {
    match s.find('/') {
        Some(slash) => (&s[..slash], &s[slash + 1..]),
        None => (s, ""),
    }
}

/// Drop `userinfo@` (using the last `@` so a secret containing `@` cannot leak).
fn strip_userinfo(authority: &str) -> &str {
    match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    }
}

/// Lowercase the host and drop a well-known default git port.
fn canonical_host(host_port: &str) -> String {
    let lowered = host_port.to_ascii_lowercase();
    if let Some((host, port)) = lowered.rsplit_once(':') {
        if matches!(port, "22" | "80" | "443" | "9418") {
            return host.to_string();
        }
    }
    lowered
}

fn trim_slashes(path: &str) -> &str {
    path.trim_matches('/')
}

/// Trim surrounding slashes and a trailing `.git`.
fn clean_path(path: &str) -> String {
    let path = trim_slashes(path);
    path.len()
        .checked_sub(4)
        .filter(|&at| {
            path.get(at..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(".git"))
        })
        .and_then(|at| path.get(..at))
        .unwrap_or(path)
        .to_string()
}

#[cfg(feature = "git-history")]
pub use history::{head_at, HeadAt};

#[cfg(feature = "git-history")]
mod history {
    use std::path::Path;

    /// What HEAD pointed at at one moment, as the repository's HEAD reflog recorded
    /// it. These are `lore_reflog` observations: Lore read them from the
    /// repository, and they describe the moment itself, not the time of reading.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct HeadAt {
        /// The commit HEAD pointed at (full hex).
        pub commit_sha: String,
        /// When the reflog entry that moved HEAD there was written, in ms.
        pub entry_ms: i64,
        /// The branch HEAD was on, from the latest checkout entry at or before the
        /// moment. `None` when HEAD was detached, or when no checkout entry in the
        /// reflog says.
        pub branch: Option<String>,
    }

    /// The commit HEAD pointed at in the repository containing `path` at `at_ms`,
    /// read from HEAD's reflog (the worktree's own, for a linked worktree).
    ///
    /// Returns `None` when the reflog cannot be read, or when its oldest entry is
    /// newer than `at_ms`: an expired or missing reflog cannot say, and the oldest
    /// entry is not an answer for a time before it. Read-only.
    #[must_use]
    pub fn head_at(path: &Path, at_ms: i64) -> Option<HeadAt> {
        if !path.is_absolute() {
            return None;
        }
        let repo = gix::discover(path).ok()?;
        let head = repo.find_reference("HEAD").ok()?;
        let mut log = head.log_iter();
        let lines = log.all().ok()??;
        let entries = lines.filter_map(Result::ok).map(|line| ReflogEntry {
            ms: line.signature.seconds().saturating_mul(1000),
            new_oid: line.new_oid().to_hex().to_string(),
            message: line.message.to_string(),
        });
        head_at_in(entries, at_ms)
    }

    /// One HEAD reflog line, oldest first in a file.
    struct ReflogEntry {
        ms: i64,
        new_oid: String,
        message: String,
    }

    fn head_at_in(entries: impl IntoIterator<Item = ReflogEntry>, at_ms: i64) -> Option<HeadAt> {
        let mut found: Option<HeadAt> = None;
        let mut branch: Option<String> = None;
        for (i, entry) in entries.into_iter().enumerate() {
            if i == 0 && entry.ms > at_ms {
                return None;
            }
            if entry.ms > at_ms {
                break;
            }
            if let Some(to) = checkout_target(&entry.message) {
                branch = (!looks_like_oid(to)).then(|| to.to_string());
            }
            if entry.new_oid.bytes().all(|b| b == b'0') {
                continue;
            }
            found = Some(HeadAt {
                commit_sha: entry.new_oid,
                entry_ms: entry.ms,
                branch: None,
            });
        }
        found.map(|head| HeadAt { branch, ..head })
    }

    /// The `<to>` of a `checkout: moving from <from> to <to>` reflog message.
    fn checkout_target(message: &str) -> Option<&str> {
        let rest = message.trim().strip_prefix("checkout: moving from ")?;
        let (_, to) = rest.rsplit_once(" to ")?;
        Some(to.trim()).filter(|to| !to.is_empty())
    }

    fn looks_like_oid(s: &str) -> bool {
        s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn entry(secs: i64, oid: &str, message: &str) -> ReflogEntry {
            ReflogEntry {
                ms: secs * 1000,
                new_oid: oid.repeat(40 / oid.len()),
                message: message.to_string(),
            }
        }

        #[test]
        fn head_at_picks_the_last_entry_at_or_before_the_moment() {
            let log = || {
                vec![
                    entry(100, "a", "clone: from github.com/org/repo"),
                    entry(200, "b", "checkout: moving from main to feat"),
                    entry(300, "c", "commit: more"),
                    entry(400, "d", "checkout: moving from feat to 1234567abc"),
                ]
            };
            assert_eq!(head_at_in(log(), 99_999), None, "before the oldest entry");
            let at = head_at_in(log(), 100_000).unwrap();
            assert_eq!(
                (at.commit_sha.as_str(), at.branch),
                ("a".repeat(40).as_str(), None)
            );
            let at = head_at_in(log(), 350_000).unwrap();
            assert_eq!(at.commit_sha, "c".repeat(40));
            assert_eq!(at.entry_ms, 300_000);
            assert_eq!(at.branch.as_deref(), Some("feat"));
            let at = head_at_in(log(), 500_000).unwrap();
            assert_eq!(at.commit_sha, "d".repeat(40));
            assert_eq!(at.branch, None, "a checkout to a commit is detached");
        }

        #[test]
        fn head_at_skips_entries_that_point_at_no_commit() {
            let log = vec![
                entry(100, "a", "commit: x"),
                entry(200, "0", "branch: deleted"),
            ];
            assert_eq!(head_at_in(log, 300_000).unwrap().commit_sha, "a".repeat(40));
            assert_eq!(head_at_in(Vec::new(), 300_000), None);
        }

        #[test]
        fn head_at_reads_a_real_reflog() {
            let temp = tempfile::tempdir().unwrap();
            let repo = temp.path();
            let git = |args: &[&str], date: &str| {
                let out = std::process::Command::new("git")
                    .args([
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@t",
                        "-c",
                        "core.logAllRefUpdates=true",
                    ])
                    .args(args)
                    .current_dir(repo)
                    .env("GIT_COMMITTER_DATE", date)
                    .env("GIT_AUTHOR_DATE", date)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            git(&["init", "-q", "-b", "main"], "1000000000 +0000");
            git(
                &["commit", "-q", "--allow-empty", "-m", "one"],
                "1000000000 +0000",
            );
            let first = git(&["rev-parse", "HEAD"], "1000000000 +0000");
            git(&["switch", "-q", "-c", "feat"], "1000000100 +0000");
            git(
                &["commit", "-q", "--allow-empty", "-m", "two"],
                "1000000200 +0000",
            );
            let second = git(&["rev-parse", "HEAD"], "1000000200 +0000");

            let repo = repo.canonicalize().unwrap();
            assert_eq!(head_at(&repo, 999_999_999_000), None);
            assert_eq!(head_at(&repo, 1_000_000_050_000).unwrap().commit_sha, first);
            let at = head_at(&repo, 1_000_000_300_000).unwrap();
            assert_eq!(at.commit_sha, second);
            assert_eq!(at.branch.as_deref(), Some("feat"));
            assert_eq!(head_at(Path::new("relative"), 1), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_credentials_and_canonicalizes() {
        let raw_url = concat!("https://user:ghp", "_secrettoken@github.com/org/repo.git");
        let out = normalize_remote_url(raw_url).unwrap();
        assert_eq!(out, "github.com/org/repo");
        assert!(!out.contains(concat!("ghp", "_secrettoken")));
        assert!(!out.contains('@'));
    }

    #[test]
    fn normalizes_scp_scheme_and_bare_forms_identically() {
        let canonical = "github.com/org/repo";
        assert_eq!(
            normalize_remote_url("git@github.com:org/repo.git").as_deref(),
            Some(canonical)
        );
        assert_eq!(
            normalize_remote_url("ssh://git@github.com:22/org/repo.git").as_deref(),
            Some(canonical)
        );
        assert_eq!(
            normalize_remote_url("https://github.com/org/repo").as_deref(),
            Some(canonical)
        );
        // Bare form (as recorded in the Codex fixture).
        assert_eq!(
            normalize_remote_url("github.com/org/repo").as_deref(),
            Some(canonical)
        );
    }

    #[test]
    fn lowercases_host_but_preserves_path_case() {
        assert_eq!(
            normalize_remote_url("HTTPS://GitHub.com/Org/Repo.git").as_deref(),
            Some("github.com/Org/Repo")
        );
    }

    #[test]
    fn keeps_non_default_port() {
        assert_eq!(
            normalize_remote_url("ssh://git@host.example.com:2222/team/repo.git").as_deref(),
            Some("host.example.com:2222/team/repo")
        );
    }

    #[test]
    fn empty_input_is_none() {
        assert!(normalize_remote_url("").is_none());
        assert!(normalize_remote_url("   ").is_none());
        assert!(normalize_remote_url("https://github.com/org/repo\n/bad").is_none());
        assert!(normalize_remote_url("https://github.com/org/repo with space").is_none());
        assert!(normalize_remote_url("https://github.com/org/repo\0evil").is_none());
    }

    #[test]
    fn multiple_at_signs_do_not_leak_userinfo() {
        // An `@` inside the userinfo must not be mistaken for the host boundary.
        let out = normalize_remote_url("https://user:p@ss@gitlab.example.com/g/p.git").unwrap();
        assert_eq!(out, "gitlab.example.com/g/p");
    }

    #[test]
    fn normalize_remote_url_with_git_protocol_and_custom_users() {
        assert_eq!(
            normalize_remote_url("git://github.com/org/repo.git").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_remote_url(
                "git+ssh://custom_user:secret_token@gitlab.example.com:9418/org/repo.git"
            )
            .as_deref(),
            Some("gitlab.example.com/org/repo")
        );
        assert_eq!(
            normalize_remote_url("git@ssh.dev.azure.com:v3/Company/Project/Repo").as_deref(),
            Some("ssh.dev.azure.com/v3/Company/Project/Repo")
        );
    }

    #[test]
    fn normalize_remote_url_with_ports_and_bitbucket_urls() {
        assert_eq!(
            normalize_remote_url("https://bitbucket.org/team/project.git/").as_deref(),
            Some("bitbucket.org/team/project")
        );
        assert_eq!(
            normalize_remote_url("ssh://git@bitbucket.org:7999/team/project.git").as_deref(),
            Some("bitbucket.org:7999/team/project")
        );
        assert_eq!(
            normalize_remote_url("http://custom-host.internal:8080/repos/myrepo.git").as_deref(),
            Some("custom-host.internal:8080/repos/myrepo")
        );
        assert_eq!(
            normalize_remote_url("https://github.com/org/repo.GIT").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_remote_url("git@github.com:org/repo.Git/").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_remote_url("https://example.com/org/日本").as_deref(),
            Some("example.com/org/日本")
        );
    }

    #[test]
    fn normalize_remote_url_credentials_and_bare_host() {
        assert_eq!(
            normalize_remote_url("https://user:password@github.com/org/repo.git").as_deref(),
            Some("github.com/org/repo")
        );
        assert_eq!(
            normalize_remote_url("git+ssh://deploy-token:secret@gitlab.com/group/repo").as_deref(),
            Some("gitlab.com/group/repo")
        );
        assert_eq!(
            normalize_remote_url("github.com/just/path.git").as_deref(),
            Some("github.com/just/path")
        );
        assert_eq!(
            normalize_remote_url("github.com").as_deref(),
            Some("github.com")
        );
        assert_eq!(normalize_remote_url("  \t\n "), None);
    }

    #[test]
    fn normalize_remote_url_scp_with_credentials_and_non_ascii() {
        assert_eq!(
            normalize_remote_url("custom_user:secret_token@gitlab.example.com:org/repo.git")
                .as_deref(),
            Some("gitlab.example.com/org/repo")
        );
        assert_eq!(
            normalize_remote_url("ユーザー:パスワード@github.com:org/日本.git").as_deref(),
            Some("github.com/org/日本")
        );
    }
}
