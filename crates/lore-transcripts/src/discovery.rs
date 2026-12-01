//! Read-only discovery for the detached learner. The caller supplies both host homes.

use crate::Agent;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Regular native transcript candidates, ordered by path.
    pub files: Vec<PathBuf>,
    /// Paths that could not be inspected or require an unsupported format.
    pub unavailable: Vec<PathBuf>,
}

/// Scan Claude's projects and Codex's active and archived rollouts. A missing
/// archive is normal. An unreadable source leaves other sources discoverable.
#[must_use]
pub fn scan(claude_config_dir: &Path, codex_home: &Path) -> Scan {
    let mut scan = Scan::default();
    scan.root(claude_config_dir.join("projects"), Agent::Claude, false);
    scan.root(codex_home.join("sessions"), Agent::Codex, false);
    scan.root(codex_home.join("archived_sessions"), Agent::Codex, true);
    scan.files.sort_unstable();
    scan.unavailable.sort_unstable();
    scan.unavailable.dedup();
    scan
}

impl Scan {
    fn root(&mut self, root: PathBuf, agent: Agent, optional: bool) {
        match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if optional && error.kind() == ErrorKind::NotFound => return,
            _ => {
                self.unavailable.push(root);
                return;
            }
        }

        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                self.unavailable.push(dir);
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    self.unavailable.push(dir.clone());
                    continue;
                };
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    self.unavailable.push(path);
                    continue;
                };
                // Claude's root sessions are files directly under each project.
                // Nested session directories contain subagents and other artifacts.
                if kind.is_dir() && (agent == Agent::Codex || dir == root) {
                    pending.push(path);
                } else if kind.is_file() {
                    let name = entry.file_name();
                    let bytes = name.as_encoded_bytes();
                    match agent {
                        Agent::Claude
                            if dir != root
                                && !bytes.starts_with(b"agent-")
                                && bytes.ends_with(b".jsonl") =>
                        {
                            self.files.push(path)
                        }
                        Agent::Codex if bytes.starts_with(b"rollout-") => {
                            if bytes.ends_with(b".jsonl") {
                                self.files.push(path);
                            } else if bytes.ends_with(b".jsonl.zst") {
                                self.unavailable.push(path);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let root = std::env::temp_dir().join(format!(
                    "lore-discovery-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&root) {
                    Ok(()) => return Self(root),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    result => result.unwrap(),
                }
            }
        }

        fn file(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"{}\n").unwrap();
            path
        }

        fn scan(&self) -> Scan {
            scan(&self.0.join("claude"), &self.0.join("codex"))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn finds_root_sessions_and_reports_compressed_rollouts() {
        let f = Fixture::new();
        let main = f.file("claude/projects/proj/セッション.jsonl");
        let active = f.file("codex/sessions/2026/11/01/rollout-active.jsonl");
        let archived = f.file("codex/archived_sessions/rollout-archived.jsonl");
        let compressed = f.file("codex/sessions/rollout-packed.jsonl.zst");
        f.file("claude/projects/proj/セッション/subagents/agent-123.jsonl");
        f.file("claude/projects/proj/agent-legacy.jsonl");
        f.file("claude/projects/proj/notes.txt");
        f.file("codex/sessions/metadata.jsonl");

        let result = f.scan();
        assert_eq!(result.files, [main, archived, active]);
        assert_eq!(result.unavailable, [compressed]);
    }

    #[test]
    fn distinguishes_empty_missing_and_reappearing_sources() -> io::Result<()> {
        let f = Fixture::new();
        fs::create_dir_all(f.0.join("claude/projects"))?;
        let root = f.0.join("codex/sessions");
        let result = f.scan();
        assert!(result.files.is_empty());
        assert_eq!(result.unavailable, [root]);
        let resumed = f.file("codex/sessions/rollout-resumed.jsonl");
        assert_eq!(
            f.scan(),
            Scan {
                files: vec![resumed],
                unavailable: vec![]
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_at_roots_in_directories_and_in_place_of_files() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let f = Fixture::new();
        let outside = f.file("elsewhere/rollout-other.jsonl");
        let real = f.file("claude/projects/p/real.jsonl");
        fs::create_dir_all(f.0.join("codex/sessions"))?;
        symlink(&outside, f.0.join("claude/projects/p/link.jsonl"))?;
        symlink(outside.parent().unwrap(), f.0.join("codex/sessions/nested"))?;
        let archive = f.0.join("codex/archived_sessions");
        symlink(outside.parent().unwrap(), &archive)?;
        assert_eq!(
            f.scan(),
            Scan {
                files: vec![real],
                unavailable: vec![archive]
            }
        );
        Ok(())
    }
}
