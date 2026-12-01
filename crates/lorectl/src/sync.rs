use crate::cli::Invocation;
use crate::exit::{CliError, OK};
use lore_memory::vault::{resolve_dir, Vault, VaultError};
use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const KEY: &str = "lore.syncRemote";

pub fn run(invocation: &Invocation) -> Result<u8, CliError> {
    let vault = Vault::open(&resolve_dir(invocation.vault.as_deref())?)?;
    synchronize(&vault, invocation.rest.first().map(String::as_str))?;
    println!("Vault synchronized.");
    Ok(OK)
}

struct Git<'a>(&'a Path);

impl Git<'_> {
    fn output(&self, args: &[&str]) -> Result<Output, VaultError> {
        Command::new("git")
            .current_dir(self.0)
            // A caller launched by Git can otherwise redirect sync away from the vault.
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_NAMESPACE")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args([
                "-c",
                "push.followTags=false",
                "-c",
                "protocol.ext.allow=never",
            ])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| VaultError::Io("run git for vault sync".into(), e))
    }

    fn bytes(&self, args: &[&str]) -> Result<Vec<u8>, VaultError> {
        let result = self.output(args)?;
        if result.status.success() {
            Ok(result.stdout)
        } else {
            // Git transport errors may echo credentials embedded in the remote URL.
            Err(VaultError::Git(args[0].into(), "vault sync failed".into()))
        }
    }

    fn text(&self, args: &[&str]) -> Result<String, VaultError> {
        String::from_utf8(self.bytes(args)?)
            .map(|s| s.trim_end().to_owned())
            .map_err(|_| VaultError::Conflict("invalid Git reference or configuration".into()))
    }

    fn setting(&self, key: &str) -> Result<Option<String>, VaultError> {
        let out = self.output(&["config", "--local", "--get", key])?;
        match out.status.code() {
            Some(0) => String::from_utf8(out.stdout)
                .map(|s| Some(s.trim_end().to_owned()))
                .map_err(|_| VaultError::Conflict("non-UTF-8 Git configuration".into())),
            Some(1) => Ok(None),
            _ => Err(VaultError::Conflict(
                "cannot read vault Git configuration".into(),
            )),
        }
    }

    // A file added and deleted in older commits is still sent by a Git push.
    fn check_history(&self, tip: &str, checked: &mut HashSet<String>) -> Result<(), VaultError> {
        let changes = self.bytes(&[
            "log",
            "--raw",
            "-z",
            "--format=",
            "--no-renames",
            "--no-abbrev",
            "-m",
            "--root",
            tip,
            "--",
        ])?;
        let mut fields = changes
            .split(|&byte| byte == 0)
            .filter(|field| !field.is_empty());
        while let Some(header) = fields.next() {
            // --no-renames gives each NUL-terminated change header exactly one path.
            let mut modes = header
                .strip_prefix(b":")
                .unwrap_or_default()
                .split(|&b| b == b' ');
            let regular =
                |mode: Option<&[u8]>| matches!(mode, Some(b"000000" | b"100644" | b"100755"));
            let path = fields.next().unwrap_or_default();
            if !regular(modes.next()) || !regular(modes.next()) || !syncable(path) {
                return Err(VaultError::Conflict(
                    "vault history contains files outside the note vault; choose a note-only history".into(),
                ));
            }
            let blob = modes
                .nth(1)
                .and_then(|hash| std::str::from_utf8(hash).ok())
                .ok_or_else(|| VaultError::Conflict("invalid Git history record".into()))?;
            if path != b".gitignore"
                && !blob.bytes().all(|b| b == b'0')
                && checked.insert(blob.to_owned())
            {
                let body = self.bytes(&["cat-file", "blob", blob])?;
                if std::str::from_utf8(&body)
                    .ok()
                    .and_then(|s| lore_memory::note::Note::parse(s).ok())
                    .is_none()
                {
                    return Err(VaultError::Conflict("Markdown outside the Lore note format in vault history; choose a note-only history".into()));
                }
            }
        }
        Ok(())
    }
}

fn syncable(path: &[u8]) -> bool {
    path == b".gitignore"
        || (path.ends_with(b".md")
            && !path.starts_with(b"_inbox/")
            && !path
                .split(|&b| b == b'/')
                .any(|part| part.starts_with(b".")))
}

// The enclosing worker has already persisted its cursor and released the learner lock.
// A remote failure leaves the original local commit available for the next sync.
pub(crate) fn after_learning(vault: &Vault) {
    let _ = reconcile(vault, None, true);
}

pub(crate) fn at_session_start(vault: &Vault) {
    let _ = reconcile(vault, None, false);
}

fn synchronize(vault: &Vault, remote: Option<&str>) -> Result<(), VaultError> {
    reconcile(vault, remote, true)
}

fn reconcile(vault: &Vault, remote: Option<&str>, push: bool) -> Result<(), VaultError> {
    let git = Git(vault.root());
    let url = match remote {
        Some(url) => url.to_owned(),
        None => git.setting(KEY)?.ok_or_else(|| {
            VaultError::Conflict(
                "configure a private note remote with lore sync --remote URL".into(),
            )
        })?,
    };
    if !(Path::new(&url).is_absolute() || url.contains(':'))
        || url.starts_with('-')
        || url.contains(['\n', '\r'])
    {
        return Err(VaultError::Conflict("invalid vault remote".into()));
    }
    let head = git.text(&["rev-parse", "--verify", "HEAD"])?;
    let local = git.text(&["symbolic-ref", "--short", "HEAD"])?;
    let branch = git
        .setting(&format!("branch.{local}.merge"))?
        .unwrap_or_else(|| format!("refs/heads/{local}"));
    if !branch.starts_with("refs/heads/") {
        return Err(VaultError::Conflict(
            "vault upstream must be a branch".into(),
        ));
    }
    let advertised = git.text(&["ls-remote", "--heads", "--", &url, &branch])?;
    let incoming = advertised.split_whitespace().next();
    if !push && incoming.is_none_or(|oid| oid == head) {
        return Ok(());
    }
    let mut checked = HashSet::new();
    git.check_history(&head, &mut checked)?;
    if let Some(incoming) = incoming {
        git.bytes(&[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
            &url,
            &branch,
        ])?;
        git.check_history(incoming, &mut checked)?;
    }
    // Only local publication needs the vault writer lock. Neither remote operation
    // may hold it while another hook attempts to index or learn a note.
    let lock = vault.lock()?;
    if git.text(&["rev-parse", "--verify", "HEAD"])? != head
        || git.text(&["symbolic-ref", "--short", "HEAD"])? != local
    {
        return Err(VaultError::Conflict(
            "vault branch changed during sync; retry".into(),
        ));
    }
    if !git
        .bytes(&["status", "--porcelain", "--untracked-files=all"])?
        .is_empty()
    {
        return Err(VaultError::Conflict(
            "commit or stash vault changes before syncing".into(),
        ));
    }
    if let Some(incoming) = incoming.filter(|oid| *oid != head) {
        git.bytes(&[
            "merge-tree",
            "--write-tree",
            "--allow-unrelated-histories",
            &head,
            incoming,
        ])
        .map_err(|_| {
            VaultError::Conflict(format!(
                "vault merge requires attention: local {head}, remote {incoming}"
            ))
        })?;
        git.bytes(&[
            "-c",
            "user.name=Lore",
            "-c",
            "user.email=lore@localhost",
            "merge",
            "--allow-unrelated-histories",
            "--no-edit",
            "--no-overwrite-ignore",
            incoming,
        ])?;
    }
    let tip = git.text(&["rev-parse", "--verify", "HEAD"])?;
    drop(lock);
    if tip != head {
        git.check_history(&tip, &mut checked)?;
    }
    if push {
        git.bytes(&[
            "push",
            "--recurse-submodules=no",
            "--",
            &url,
            &format!("{tip}:{branch}"),
        ])?;
    }
    if remote.is_some() {
        git.bytes(&["config", "--local", KEY, &url])?;
    }
    if push || tip != head {
        vault.reindex()?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    fn commit(git: &Git<'_>, path: &str, content: &str) {
        fs::write(git.0.join(path), content).unwrap();
        git.bytes(&["add", "--", path]).unwrap();
        git.bytes(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "edit note",
        ])
        .unwrap();
    }

    #[test]
    fn two_writers_converge_and_conflicts_leave_the_vault_clean() {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("remote.git");
        let url = bare.to_str().unwrap();
        Git(dir.path()).bytes(&["init", "--bare", url]).unwrap();
        let (a, _) = Vault::init(&dir.path().join("a")).unwrap();
        fs::write(a.lore_dir().join("seen.json"), "a-cursor").unwrap();
        a.add("---\ntype: fact\ntitle: Initial\n---\nOriginal.\n")
            .unwrap();
        synchronize(&a, Some(url)).unwrap();
        let (b, _) = Vault::init(&dir.path().join("b")).unwrap();
        fs::write(b.lore_dir().join("seen.json"), "b-cursor").unwrap();
        b.add("---\ntype: fact\ntitle: On B\n---\nSecond.\n")
            .unwrap();
        synchronize(&b, Some(url)).unwrap();
        a.add("---\ntype: fact\ntitle: On A\n---\nThird.\n")
            .unwrap();
        synchronize(&a, None).unwrap();
        synchronize(&b, None).unwrap();
        assert_eq!(b.reindex().unwrap().indexed, 3);
        assert_eq!(
            fs::read_to_string(a.lore_dir().join("seen.json")).unwrap(),
            "a-cursor"
        );
        assert_eq!(
            fs::read_to_string(b.lore_dir().join("seen.json")).unwrap(),
            "b-cursor"
        );
        assert!(Git(&bare)
            .text(&["ls-tree", "-r", "--name-only", "HEAD"])
            .unwrap()
            .lines()
            .all(|path| path == ".gitignore" || path.starts_with("global/")));
        let ga = Git(a.root());
        let gb = Git(b.root());
        assert_eq!(
            ga.text(&["rev-parse", "HEAD"]).unwrap(),
            gb.text(&["rev-parse", "HEAD"]).unwrap()
        );
        let path = "global/initial.md";
        let original = fs::read_to_string(a.root().join(path)).unwrap();
        commit(&ga, path, &original.replace("Original.", "Edit from A"));
        synchronize(&a, None).unwrap();
        let version_b = original.replace("Original.", "Edit from B");
        commit(&gb, path, &version_b);
        let before = gb.text(&["rev-parse", "HEAD"]).unwrap();
        let error = synchronize(&b, None).unwrap_err();
        assert!(error.to_string().contains("vault merge requires attention"));
        assert_eq!(gb.text(&["rev-parse", "HEAD"]).unwrap(), before);
        assert_eq!(fs::read_to_string(b.root().join(path)).unwrap(), version_b);
        assert!(gb.bytes(&["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn rejects_machine_state_even_when_deleted_from_tip() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _) = Vault::init(&dir.path().join("vault")).unwrap();
        let git = Git(vault.root());
        commit(&git, "private.md", "machine state");
        git.bytes(&["rm", "private.md"]).unwrap();
        git.bytes(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "delete",
        ])
        .unwrap();
        let bare = dir.path().join("bare");
        let url = bare.to_str().unwrap();
        Git(dir.path()).bytes(&["init", "--bare", url]).unwrap();
        assert!(synchronize(&vault, Some(url))
            .unwrap_err()
            .to_string()
            .contains("note-only history"));
        assert!(Git(&bare).bytes(&["for-each-ref"]).unwrap().is_empty());
    }
}
