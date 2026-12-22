//! The git boundary: every fact about which files exist, changed, or
//! vanished comes from `git` subprocess calls, never from a
//! hand-rolled directory walk. The universe is exactly ripgrep's:
//! tracked plus untracked files, minus everything .gitignore excludes
//! — `git ls-files --cached --others --exclude-standard` IS that
//! authority. Incrementally, `git diff --name-status` between the
//! last synced commit and HEAD covers the committed churn and
//! `git status --porcelain` covers the working tree's (staged,
//! unstaged, untracked). A directory that is not a git work tree is
//! a refusal, not a fallback — a bespoke walker would re-implement
//! ignore semantics wrong.

use std::path::{Path, PathBuf};
use std::process::Command;

/// One repository, pinned to its top-level directory.
pub(crate) struct RepoWalk {
    root: PathBuf,
    /// `root` with every symlink resolved, settled once at discovery:
    /// the prefix [`RepoWalk::inside`] holds each read against. It is
    /// kept beside `root` rather than replacing it because `root` is
    /// what the operator typed and what every message quotes back;
    /// this is only ever a comparison boundary. `None` when the root
    /// cannot be resolved at all (it vanished between `git rev-parse`
    /// and here), which fails every read closed.
    canonical_root: Option<PathBuf>,
}

/// One path's fate between two commits, from `--name-status -z -M`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// Added, copied, or otherwise new-here: (re)import it.
    Added(String),
    /// Content or type changed: re-import (retract-then-apply makes
    /// this the same call as Added; the variants exist for reporting).
    Modified(String),
    /// Gone: retract its source.
    Deleted(String),
    /// Moved: retract `from`, import `to` — never assumed
    /// content-identical, a rename usually rides with an edit.
    Renamed { from: String, to: String },
}

impl RepoWalk {
    /// Resolves `start` to its repository root via `git rev-parse
    /// --show-toplevel`. A non-repository is an error carrying git's
    /// own words.
    pub(crate) fn discover(start: &Path) -> Result<RepoWalk, String> {
        let top = git_in(start, &["rev-parse", "--show-toplevel"])?;
        let root = String::from_utf8_lossy(&top).trim().to_string();
        if root.is_empty() {
            return Err(format!("{} is not inside a git work tree", start.display()));
        }
        let root = PathBuf::from(root);
        Ok(RepoWalk {
            canonical_root: root.canonicalize().ok(),
            root,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The commit anchor incremental syncs diff against: HEAD's sha.
    /// A repository with no commits yet refuses here — the anchor is
    /// what makes the next sync cheap.
    pub(crate) fn head(&self) -> Result<String, String> {
        let out = self
            .git(&["rev-parse", "HEAD"])
            .map_err(|error| format!("{error} — make at least one commit first"))?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// Every file ripgrep would search — tracked plus untracked,
    /// .gitignore excluded — repo-relative: the full first-run
    /// listing. `--cached` and `--others` are disjoint, so no path
    /// repeats.
    pub(crate) fn full_listing(&self) -> Result<Vec<String>, String> {
        let out = self.git(&[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])?;
        split_nul(&out)
    }

    /// Every path the working tree currently differs on — staged,
    /// unstaged, and untracked, .gitignore excluded. `--no-renames`
    /// keeps every entry a plain `XY PATH` pair (a rename shows as
    /// its delete and add), `-uall` lists untracked files
    /// individually instead of collapsing new directories.
    pub(crate) fn dirty_files(&self) -> Result<Vec<String>, String> {
        let out = self.git(&["status", "--porcelain", "-z", "-uall", "--no-renames"])?;
        Ok(split_nul(&out)?
            .into_iter()
            .filter_map(|entry| entry.get(3..).map(str::to_string))
            .collect())
    }

    /// The work list between `commit` and HEAD. `-M` turns a
    /// delete+add pair back into the rename it was.
    ///
    /// `commit` is the anchor `code-sync.json` recorded — a file in
    /// the working tree, which a hostile branch can rewrite. It rides
    /// into `git diff` as a positional argument, so anything but an
    /// object name is refused before git sees it: `--output=PATH`
    /// would otherwise make git write the diff (whose content the
    /// same branch controls) to any path this process can, `.git/
    /// hooks/pre-commit` included. A refusal degrades the caller to
    /// a full re-sync, the same path a garbage-collected anchor takes.
    pub(crate) fn changes_since(&self, commit: &str) -> Result<Vec<Change>, String> {
        // The value itself stays out of the message: it is attacker-
        // shaped by construction, and `sync` prints this to a terminal.
        if !is_object_name(commit) {
            return Err(
                "sync anchor in code-sync.json is not a commit id (expected 4 to 64 hex \
                 digits)"
                    .to_string(),
            );
        }
        let out = self.git(&["diff", "--name-status", "-z", "-M", commit, "HEAD"])?;
        let mut fields = split_nul(&out)?.into_iter();
        let mut changes = Vec::new();
        while let Some(status) = fields.next() {
            let path = fields
                .next()
                .ok_or_else(|| format!("git diff: status '{status}' with no path"))?
                .to_string();
            changes.push(match status.as_bytes().first() {
                Some(b'D') => Change::Deleted(path),
                Some(b'A') | Some(b'C') => Change::Added(path),
                Some(b'R') => {
                    let to = fields
                        .next()
                        .ok_or_else(|| format!("git diff: rename of '{path}' with no destination"))?
                        .to_string();
                    Change::Renamed { from: path, to }
                }
                // M, T (type change), and anything a future git adds:
                // re-importing is always the safe reading.
                _ => Change::Modified(path),
            });
        }
        Ok(changes)
    }

    /// Reads files as they are on disk — the same bytes ripgrep (and
    /// the agent's editor) sees, so staged, unstaged, and untracked
    /// content all land in the facts. A path that is missing (a
    /// deletion) or not UTF-8 (a binary) comes back `None`.
    pub(crate) fn read_worktree(&self, paths: &[String]) -> Vec<(String, Option<String>)> {
        paths
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    self.open_inside(path).and_then(|mut file| {
                        let mut text = String::new();
                        std::io::Read::read_to_string(&mut file, &mut text)
                            .ok()
                            .map(|_| text)
                    }),
                )
            })
            .collect()
    }

    /// Resolves one worktree-relative path to the file it actually
    /// names, or `None` when that file is not a plain file inside this
    /// repository.
    ///
    /// ripgrep — the universe this module mirrors — does not follow a
    /// symlink it meets while walking, and neither do we. To git a
    /// tracked symlink is a blob whose *content* is the link target,
    /// so following one is not reading the repository, it is reading
    /// whatever the repository points at: a hostile commit carrying
    /// `notes.rs -> ../../../.env` (or the work tree's own
    /// `.git/config`, credentials and all) would otherwise pull
    /// secrets from outside the checkout into the searchable index the
    /// next `taguru-code sync` builds, on nothing more than a `git
    /// pull` and a sync. The canonical-prefix check behind it catches
    /// the same escape made through a symlinked parent directory
    /// instead of the leaf.
    /// [`Self::inside`], opened. Reading goes through this rather than
    /// re-opening the path `inside` returned, because a check and a
    /// later open are two moments: `O_NOFOLLOW` makes the leaf's
    /// refusal part of the open itself, so a leaf swapped for a
    /// symlink after the check fails the open instead of being
    /// followed.
    ///
    /// (`O_NOFOLLOW` is a POSIX flag; off Unix the open is a plain one
    /// and only [`Self::inside`]'s own check stands, exactly as before.)
    ///
    /// What this does NOT close is the same swap made on a *directory*
    /// component of the path; sealing that needs an `openat` walk
    /// holding a descriptor per component. Not done, deliberately: it
    /// buys nothing against the attacker this guard exists for — a
    /// hostile commit, whose content never executes during a sync —
    /// and only matters against one who can already write this work
    /// tree while the sync runs, which is strictly more access than
    /// reading the file they were trying to reach through it.
    pub(crate) fn open_inside(&self, path: &str) -> Option<std::fs::File> {
        let resolved = self.inside(path)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        options.open(resolved).ok()
    }

    pub(crate) fn inside(&self, path: &str) -> Option<PathBuf> {
        let boundary = self.canonical_root.as_ref()?;
        let full = self.root.join(path);
        // symlink_metadata does not follow the leaf, which is the whole
        // point: metadata() would report the *target's* type and let a
        // link to a regular file through.
        if std::fs::symlink_metadata(&full)
            .ok()?
            .file_type()
            .is_symlink()
        {
            return None;
        }
        let resolved = full.canonicalize().ok()?;
        resolved.starts_with(boundary).then_some(resolved)
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        git_in(&self.root, args)
    }
}

/// Every git invocation this tool makes. `--no-optional-locks` (a
/// global option, so before `-C` and the subcommand): `git status`
/// otherwise opportunistically refreshes the index and takes
/// `index.lock` to write it back — and `watch` runs it every poll,
/// so the user's own `git commit`/`git add` would intermittently die
/// on "index.lock: File exists". Everything here only reads; none of
/// it needs the refresh persisted.
fn git_in(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("running git: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            stderr.trim()
        ));
    }
    Ok(output.stdout)
}

/// Whether `text` is a git object name: 4 to 64 hex digits (an
/// abbreviated or full SHA-1, or a SHA-256 name). Symbolic refs are
/// refused too — the anchor is always the sha `head()` recorded.
fn is_object_name(text: &str) -> bool {
    (4..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// NUL-separated git output as owned strings. A non-UTF-8 field is a
/// hard refusal, never a silent drop: `changes_since` pairs status
/// and path fields by position, and a vanished field would shift
/// every later pair — a real file's facts could get retracted off a
/// misread status string.
fn split_nul(bytes: &[u8]) -> Result<Vec<String>, String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| {
            std::str::from_utf8(field).map(str::to_string).map_err(|_| {
                "git reported a non-UTF-8 path — taguru-code requires UTF-8 paths".to_string()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A throwaway repo under the platform temp dir, cleaned on drop.
    struct TestRepo {
        dir: PathBuf,
    }

    impl TestRepo {
        fn new(tag: &str) -> TestRepo {
            let dir =
                std::env::temp_dir().join(format!("taguru-code-repo-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let repo = TestRepo { dir };
            repo.git(&["init", "-q", "-b", "main"]);
            repo.git(&["config", "user.email", "test@example.com"]);
            repo.git(&["config", "user.name", "test"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        }

        fn write(&self, path: &str, contents: &str) {
            let full = self.dir.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, contents).unwrap();
        }

        fn commit(&self, message: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", message]);
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn discover_finds_the_root_from_a_subdirectory_and_refuses_outside() {
        let repo = TestRepo::new("discover");
        repo.write("src/lib.rs", "fn a() {}\n");
        repo.commit("init");
        let from_sub = RepoWalk::discover(&repo.dir.join("src")).unwrap();
        assert_eq!(
            from_sub.root().canonicalize().unwrap(),
            repo.dir.canonicalize().unwrap()
        );

        let outside =
            std::env::temp_dir().join(format!("taguru-code-nonrepo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&outside).unwrap();
        assert!(RepoWalk::discover(&outside).is_err());
        let _ = fs::remove_dir_all(&outside);
    }

    /// `watch` polls `dirty_files` every tick; plain `git status`
    /// refreshes stale stat info in the index and writes it back under
    /// `index.lock`, racing the user's own git. The poll must leave
    /// the index byte-for-byte alone.
    #[test]
    fn polling_the_dirty_set_never_rewrites_the_index() {
        let repo = TestRepo::new("optional-locks");
        repo.write("src/lib.rs", "fn a() {}\n");
        repo.commit("init");
        // Content unchanged, stat info stale: exactly what makes a
        // plain `git status` refresh and rewrite the index. An mtime
        // far in the past keeps the entry out of racy-git territory.
        fs::File::options()
            .write(true)
            .open(repo.dir.join("src/lib.rs"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(978_307_200))
            .unwrap();
        let index = repo.dir.join(".git/index");
        let before = fs::read(&index).unwrap();
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        assert!(walk.dirty_files().unwrap().is_empty());
        assert_eq!(
            fs::read(&index).unwrap(),
            before,
            "the dirty-set poll must not write the index"
        );
    }

    #[test]
    fn full_listing_is_the_ripgrep_universe_and_head_requires_a_commit() {
        let repo = TestRepo::new("listing");
        repo.write(".gitignore", "target/\n.taguru/\n");
        repo.write("src/lib.rs", "fn a() {}\n");
        repo.write("target/out.rs", "fn generated() {}\n");
        repo.write(".taguru/state", "x");
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        assert!(walk.head().is_err(), "no commits yet must refuse");
        repo.commit("init");
        // 40 hex digits under sha1, 64 under sha256: which one `git init`
        // picks is the machine's own `init.defaultObjectFormat`.
        let head = walk.head().unwrap();
        assert!(matches!(head.len(), 40 | 64), "{head}");
        // An untracked (but not ignored) file joins the listing; the
        // ignored ones never do — exactly what ripgrep would search.
        repo.write("src/untracked.rs", "fn scratch() {}\n");
        let mut listing = walk.full_listing().unwrap();
        listing.sort();
        assert_eq!(
            listing,
            vec![".gitignore", "src/lib.rs", "src/untracked.rs"]
        );
    }

    #[test]
    fn dirty_files_reports_staged_unstaged_and_untracked_never_ignored() {
        let repo = TestRepo::new("dirty");
        repo.write(".gitignore", "secret.env\n");
        repo.write("src/clean.rs", "fn clean() {}\n");
        repo.write("src/edited.rs", "fn old() {}\n");
        repo.commit("base");
        assert!(walk_of(&repo).dirty_files().unwrap().is_empty());

        repo.write("src/edited.rs", "fn new_version() {}\n"); // unstaged
        repo.write("src/staged.rs", "fn staged() {}\n");
        repo.git(&["add", "src/staged.rs"]); // staged
        repo.write("newdir/untracked.rs", "fn fresh() {}\n"); // untracked, new dir
        repo.write("secret.env", "TOKEN=x\n"); // ignored
        let mut dirty = walk_of(&repo).dirty_files().unwrap();
        dirty.sort();
        assert_eq!(
            dirty,
            vec!["newdir/untracked.rs", "src/edited.rs", "src/staged.rs"]
        );
    }

    fn walk_of(repo: &TestRepo) -> RepoWalk {
        RepoWalk::discover(&repo.dir).unwrap()
    }

    #[test]
    fn read_worktree_serves_disk_bytes_and_none_for_missing() {
        let repo = TestRepo::new("cat");
        repo.write("src/a.rs", "fn committed() {}\n");
        repo.commit("base");
        // The working tree wins over HEAD: the edit is what an agent
        // (and ripgrep) sees, so it is what the facts must carry.
        repo.write("src/a.rs", "fn edited() {}\n");
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        let contents = walk.read_worktree(&["src/a.rs".to_string(), "src/nope.rs".to_string()]);
        assert_eq!(
            contents[0],
            ("src/a.rs".to_string(), Some("fn edited() {}\n".to_string()))
        );
        assert_eq!(contents[1], ("src/nope.rs".to_string(), None));
    }

    /// A tracked symlink is a blob whose content is its target, never
    /// a window onto the target: following one would let any repository
    /// an agent syncs read whatever it can name — a secret beside the
    /// checkout, or the work tree's own `.git/config` and the
    /// credentials a remote URL carries — into a searchable index.
    #[test]
    fn read_worktree_never_follows_a_symlink_out_of_the_repository() {
        let repo = TestRepo::new("symlink");
        repo.write("src/real.rs", "fn real() {}\n");
        repo.commit("base");

        // The secret lives beside the repository, the way a checkout
        // sits next to the environment file of the service it builds.
        let secret = repo.dir.parent().unwrap().join(format!(
            "taguru-code-symlink-secret-{}.env",
            std::process::id()
        ));
        fs::write(&secret, "TOKEN=super-secret\n").unwrap();

        std::os::unix::fs::symlink(&secret, repo.dir.join("src/escape.rs")).unwrap();
        std::os::unix::fs::symlink(repo.dir.join(".git/config"), repo.dir.join("src/dotgit.rs"))
            .unwrap();
        // An in-repo directory reached through a symlink is the same
        // escape wearing a parent instead of a leaf.
        std::os::unix::fs::symlink(repo.dir.parent().unwrap(), repo.dir.join("up")).unwrap();
        repo.git(&["add", "-A"]);
        repo.commit("links");

        let walk = RepoWalk::discover(&repo.dir).unwrap();
        let contents = walk.read_worktree(&[
            "src/real.rs".to_string(),
            "src/escape.rs".to_string(),
            "src/dotgit.rs".to_string(),
            format!("up/{}", secret.file_name().unwrap().to_string_lossy()),
        ]);
        assert_eq!(
            contents[0],
            (
                "src/real.rs".to_string(),
                Some("fn real() {}\n".to_string())
            ),
            "a plain file inside the repository still reads"
        );
        assert_eq!(
            contents[1],
            ("src/escape.rs".to_string(), None),
            "a symlink out of the repository must not be read"
        );
        assert_eq!(
            contents[2],
            ("src/dotgit.rs".to_string(), None),
            "a symlink into .git must not be read either"
        );
        assert_eq!(
            contents[3].1, None,
            "the same escape through a symlinked parent must not be read"
        );

        let _ = fs::remove_file(&secret);
    }

    /// The guard is a boundary check, not a blanket refusal: the plain
    /// files the sync exists to read keep reading, and `inside` hands
    /// back the resolved path for them.
    #[test]
    fn inside_admits_a_plain_file_and_refuses_what_is_not_one() {
        let repo = TestRepo::new("inside");
        repo.write("src/a.rs", "fn a() {}\n");
        repo.commit("base");
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        assert_eq!(
            walk.inside("src/a.rs"),
            Some(repo.dir.join("src/a.rs").canonicalize().unwrap())
        );
        assert_eq!(walk.inside("src/missing.rs"), None);
        assert_eq!(
            walk.inside("../"),
            None,
            "a relative path climbing out of the root resolves outside the boundary"
        );
    }

    #[test]
    fn changes_since_reports_adds_edits_deletes_and_renames() {
        let repo = TestRepo::new("changes");
        repo.write("src/keep.rs", "fn keep() {}\n");
        repo.write("src/gone.rs", "fn gone() {}\n");
        repo.write(
            "src/moved.rs",
            "fn moved() {}\nfn stays_recognizable() {}\n",
        );
        repo.commit("base");
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        let base = walk.head().unwrap();

        repo.write("src/keep.rs", "fn keep() {}\nfn extra() {}\n");
        repo.write("src/new.rs", "fn fresh() {}\n");
        fs::remove_file(repo.dir.join("src/gone.rs")).unwrap();
        fs::rename(
            repo.dir.join("src/moved.rs"),
            repo.dir.join("src/renamed.rs"),
        )
        .unwrap();
        repo.commit("churn");

        let mut changes = walk.changes_since(&base).unwrap();
        changes.sort_by_key(|change| format!("{change:?}"));
        assert_eq!(
            changes,
            vec![
                Change::Added("src/new.rs".into()),
                Change::Deleted("src/gone.rs".into()),
                Change::Modified("src/keep.rs".into()),
                Change::Renamed {
                    from: "src/moved.rs".into(),
                    to: "src/renamed.rs".into(),
                },
            ]
        );
        assert!(
            walk.changes_since(&walk.head().unwrap())
                .unwrap()
                .is_empty(),
            "HEAD to HEAD is an empty work list"
        );
    }

    /// The Err this produces is what sync's full-re-sync fallback
    /// keys on — the anchor commit can genuinely vanish (rebase then
    /// gc), so the refusal is a real code path, not a formality.
    #[test]
    fn changes_since_refuses_a_commit_the_repository_does_not_have() {
        let repo = TestRepo::new("unknown-anchor");
        repo.write("src/a.rs", "fn a() {}\n");
        repo.commit("base");
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        assert!(
            walk.changes_since("0000000000000000000000000000000000000000")
                .is_err()
        );
    }

    /// The anchor comes from a file a hostile branch can rewrite and
    /// rides into `git diff` as a positional argument: anything but an
    /// object name is refused before git sees it. `--output=PATH`
    /// would otherwise make git write the diff to that path.
    #[test]
    fn changes_since_refuses_an_anchor_that_is_not_an_object_name() {
        let repo = TestRepo::new("anchor-shape");
        repo.write("src/a.rs", "fn a() {}\n");
        repo.commit("base");
        let walk = RepoWalk::discover(&repo.dir).unwrap();
        let planted = repo.dir.join(".git").join("hooks").join("pre-commit");
        let _ = fs::remove_file(&planted);
        let injection = format!("--output={}", planted.display());
        for anchor in [injection.as_str(), "-p", "HEAD", "main", "", "abc", "xyz1"] {
            let error = walk
                .changes_since(anchor)
                .expect_err("a non-hex anchor must be refused");
            assert!(error.contains("not a commit id"), "{anchor:?}: {error}");
            // Never echoed: the value is attacker-shaped and reaches a
            // terminal through `sync`'s stderr.
            if !anchor.is_empty() {
                assert!(!error.contains(anchor), "{anchor:?}: {error}");
            }
        }
        assert!(
            !planted.exists(),
            "git must never have run with the injected --output argument"
        );
        // A real (abbreviated) sha still diffs.
        let head = walk.head().unwrap();
        assert!(walk.changes_since(&head[..7]).unwrap().is_empty());
        assert!(is_object_name(&head));
        assert!(is_object_name(&"f".repeat(64)));
        assert!(!is_object_name(&"f".repeat(65)));
    }
}
