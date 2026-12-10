use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::report::{Claim, DiffClaim, PathAction};

#[derive(Clone)]
pub enum Verdict {
    Confirmed,
    Contradicted,
    NotCheckable,
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Contradicted => "contradicted",
            Self::NotCheckable => "not checkable",
        }
    }
}

#[derive(Clone)]
pub struct Finding {
    pub verdict: Verdict,
    pub evidence: String,
}

struct Change {
    status: String,
    paths: Vec<String>,
}

pub struct Repository {
    path: PathBuf,
    git_dir: Option<PathBuf>,
    /// Every cleanliness statement in one run is checked against this one observation.
    clean_tree: std::cell::OnceCell<Result<Finding, String>>,
}

impl Repository {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let mut repository = Self {
            path,
            git_dir: None,
            clean_tree: std::cell::OnceCell::new(),
        };
        let output = repository.git(&["rev-parse", "--is-inside-work-tree"])?;
        if !output.status.success() || output.stdout != b"true\n" {
            return Err(format!(
                "{} is not an accessible working Git repository: {}",
                repository.path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let root = successful_text(repository.git(&["rev-parse", "--show-toplevel"])?)?;
        repository.path = PathBuf::from(root.strip_suffix('\n').ok_or("missing repository root")?);
        Ok(repository)
    }

    fn git(&self, args: &[&str]) -> Result<Output, String> {
        let mut command = Command::new("git");
        if let Some(directory) = &self.git_dir {
            command
                .arg("--git-dir")
                .arg(directory)
                .arg("--work-tree")
                .arg(&self.path);
        }
        command
            .args([
                "--no-optional-locks",
                "--no-replace-objects",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-C",
            ])
            .arg(&self.path)
            .args(args)
            // git(1): an empty allowlist denies every transport, including
            // direct promisor prefetches that bypass the lazy-fetch guard.
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            // Git reads $XDG_CONFIG_HOME/git/ignore and git/attributes, or the same files under
            // ~/.config, without any configuration naming them. /dev/null/git/... cannot exist and
            // ENOTDIR is not reported, so personal rules are excluded like global configuration.
            .env("XDG_CONFIG_HOME", "/dev/null")
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_REPLACE_REF_BASE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_NAMESPACE")
            .output()
            .map_err(|error| format!("cannot run git: {error}; install Git and check --repo"))
    }

    pub fn verify(&self, claim: &Claim) -> Finding {
        let result = match claim {
            Claim::Commit(hash) => self.commit(hash),
            Claim::File(path) => self.file(path),
            Claim::CleanTree => self
                .clean_tree
                .get_or_init(|| self.clean_tree_with(|| {}))
                .clone(),
            Claim::Diff(_) => Err("no base commit evidence".into()),
            Claim::Pushed { .. } => Err("no tracking ref evidence".into()),
            Claim::Tests { .. } => Err("no supplied log".into()),
            Claim::Unsupported(reason) => Ok(Finding {
                verdict: Verdict::NotCheckable,
                evidence: reason.to_owned(),
            }),
        };
        result.unwrap_or_else(|evidence| Finding {
            verdict: Verdict::NotCheckable,
            evidence,
        })
    }

    fn changes(
        &self,
        base: Option<&str>,
        renames: bool,
    ) -> Result<(String, String, Vec<Change>), String> {
        let base = base.ok_or("supply --base COMMIT to inspect the committed diff through HEAD")?;
        let base = successful_text(self.git(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ])?)?
        .trim()
        .to_owned();
        let head = successful_text(self.git(&["rev-parse", "--verify", "HEAD^{commit}"])?)?
            .trim()
            .to_owned();
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--ignore-submodules=none",
            "--name-status",
            "-z",
        ];
        // git-diff(1): scope and addition/deletion claims need only endpoints.
        // Exhaustive similarity matching is necessary only for rename claims.
        if renames {
            args.extend(["--find-renames=50%", "-l0"]);
        } else {
            args.push("--no-renames");
        }
        args.extend([&base, &head, "--"]);
        let text = successful_text(self.git(&args)?)?;
        let mut fields = text.split_terminator('\0');
        let mut changes = Vec::new();
        while let Some(status) = fields.next() {
            let count = if status.starts_with(['R', 'C']) { 2 } else { 1 };
            let paths: Vec<_> = (0..count)
                .map(|_| {
                    fields
                        .next()
                        .map(str::to_owned)
                        .ok_or("incomplete diff record")
                })
                .collect::<Result<_, _>>()?;
            changes.push(Change {
                status: status.to_owned(),
                paths,
            });
        }
        Ok((base, head, changes))
    }

    fn entry_mode(&self, revision: &str, path: &str) -> Result<Option<String>, String> {
        let text = successful_text(self.git(&[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            revision,
            "--",
            path,
        ])?)?;
        Ok(text.split_once(' ').map(|(mode, _)| mode.to_owned()))
    }

    fn blob_entry(&self, revision: &str, path: &str) -> Result<bool, String> {
        Ok(matches!(
            self.entry_mode(revision, path)?.as_deref(),
            Some("100644" | "100755" | "120000")
        ))
    }

    pub fn verify_diff(&self, claim: &DiffClaim, base: Option<&str>) -> Finding {
        let result = self.changes(base, matches!(claim, DiffClaim::Action(PathAction::Renamed { .. }))).and_then(|(base, head, changes)| {
            match claim {
                DiffClaim::DidNotModify(path) => {
                    if !self.blob_entry(&base, path)? && !self.blob_entry(&head, path)? {
                        return Err("exclusion requires a literal file present at a diff endpoint; directories, missing paths and submodule contents are not checkable".into());
                    }
                }
                DiffClaim::Action(action) => {
                    let paths = match action {
                        PathAction::Added(path) | PathAction::Deleted(path) => vec![path],
                        PathAction::Renamed { from, to } => from.iter().chain(std::iter::once(to)).collect(),
                    };
                    for path in paths {
                        let modes = [self.entry_mode(&base, path)?, self.entry_mode(&head, path)?];
                        if modes.iter().any(|mode| mode.as_deref() == Some("160000")) {
                            return Err("file actions do not check submodule entries".into());
                        }
                        // The diff lists the files inside a directory, never the directory itself.
                        if modes.iter().any(|mode| mode.as_deref() == Some("040000")) {
                            return Err("file actions do not check directories; name each file".into());
                        }
                    }
                }
                _ => {}
            }
            let paths: Vec<_> = changes.iter().flat_map(|change| change.paths.iter()).collect();
            let matches = match claim {
                DiffClaim::OnlyTouched(allowed) => {
                    let unlisted: Vec<_> = paths.iter().filter(|p| !allowed.contains(p)).collect();
                    if !unlisted.is_empty() {
                        // The diff lists the files inside a directory, never the directory itself,
                        // so changes inside a listed directory cannot be matched either way. A change
                        // outside every entry still contradicts the allowlist.
                        let mut directories = Vec::new();
                        for path in allowed {
                            let modes = [self.entry_mode(&base, path)?, self.entry_mode(&head, path)?];
                            if modes.iter().any(|mode| mode.as_deref() == Some("040000")) {
                                directories.push(path);
                            }
                        }
                        let inside = |path: &str| directories.iter().any(|directory| path.strip_prefix(directory.as_str()).is_some_and(|rest| rest.starts_with('/')));
                        if unlisted.iter().all(|path| inside(path)) {
                            return Err("allowlist names a directory, but the diff lists only the files inside it; name each file".into());
                        }
                    }
                    unlisted.is_empty()
                }
                DiffClaim::DidNotModify(path) => !paths.contains(&path),
                DiffClaim::Action(action) => changes.iter().any(|change| match action {
                    PathAction::Added(path) => (change.status == "A" || change.status.starts_with('R')) && change.paths.last() == Some(path),
                    PathAction::Deleted(path) => (change.status == "D" || change.status.starts_with('R')) && change.paths.first() == Some(path),
                    PathAction::Renamed { from, to } => change.status.starts_with('R') && change.paths.last() == Some(to) && from.as_ref().is_none_or(|from| change.paths.first() == Some(from)),
                }),
            };
            Ok(Finding {
                verdict: if matches { Verdict::Confirmed } else { Verdict::Contradicted },
                evidence: format!("committed diff {base}..{head}: {}; excludes working-tree changes and intermediate edits", changes.iter().map(|c| format!("{} {}", c.status, c.paths.join(" -> "))).collect::<Vec<_>>().join("; ")),
            })
        });
        result.unwrap_or_else(|evidence| Finding {
            verdict: Verdict::NotCheckable,
            evidence,
        })
    }

    pub fn pushed(&self, pushed: bool, commit: Option<&str>, remote: Option<&str>) -> Finding {
        let result = self.pushed_evidence(pushed, commit, remote);
        result.unwrap_or_else(|evidence| Finding {
            verdict: Verdict::NotCheckable,
            evidence,
        })
    }

    fn pushed_evidence(
        &self,
        pushed: bool,
        commit: Option<&str>,
        remote: Option<&str>,
    ) -> Result<Finding, String> {
        let remote =
            remote.ok_or("supply --remote-ref refs/remotes/NAME/BRANCH; no network is used")?;
        if !remote.starts_with("refs/remotes/")
            || !self.git(&["check-ref-format", remote])?.status.success()
        {
            return Err("--remote-ref must name a full local refs/remotes/ ref".into());
        }
        let target = successful_text(self.git(&["show-ref", "--verify", "--hash", remote])?)?;
        let target = target.trim();
        successful_text(self.git(&["cat-file", "-e", &format!("{target}^{{commit}}")])?)?;
        let resolved = if let Some(hash) = commit {
            let objects =
                successful_text(self.git(&["rev-parse", &format!("--disambiguate={hash}")])?)?;
            let objects: Vec<_> = objects.lines().collect();
            let [object] = objects.as_slice() else {
                return Err("explicit hash must identify exactly one local commit object".into());
            };
            if successful_text(self.git(&["cat-file", "-t", object])?)?.trim() != "commit" {
                return Err("explicit hash does not identify a commit object".into());
            }
            (*object).to_owned()
        } else {
            successful_text(self.git(&["rev-parse", "--verify", "HEAD^{commit}"])?)?
                .trim()
                .to_owned()
        };
        let resolved = resolved.as_str();
        let mut evidence = Vec::new();
        let mut matches = true;
        {
            let output = self.git(&["merge-base", "--is-ancestor", resolved, target])?;
            let present = match output.status.code() {
                Some(0) => true,
                Some(1) => {
                    if successful_text(self.git(&["rev-parse", "--is-shallow-repository"])?)?.trim()
                        == "true"
                    {
                        return Err(
                            "shallow history cannot establish absence from tracking-ref ancestry"
                                .into(),
                        );
                    }
                    false
                }
                _ => {
                    return Err(format!(
                        "cannot compare ancestry: {}",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
            };
            matches &= present == pushed;
            evidence.push(format!(
                "{resolved} {} reachable",
                if present { "is" } else { "is not" }
            ));
        }
        Ok(Finding {
            verdict: if matches {
                Verdict::Confirmed
            } else {
                Verdict::Contradicted
            },
            evidence: format!(
                "{} from {remote} at {target}; local snapshot only, not current server state or push history",
                evidence.join("; ")
            ),
        })
    }

    fn commit(&self, hash: &str) -> Result<Finding, String> {
        let output = self.git(&["rev-parse", &format!("--disambiguate={hash}")])?;
        let text = successful_text(output)?;
        let objects: Vec<_> = text.lines().collect();
        match objects.as_slice() {
            [] => Ok(Finding {
                verdict: Verdict::Contradicted,
                evidence: format!("no local object matches {hash}"),
            }),
            [object] => {
                let kind = successful_text(self.git(&["cat-file", "-t", object])?)?;
                Ok(Finding {
                    verdict: if kind.trim() == "commit" {
                        Verdict::Confirmed
                    } else {
                        Verdict::Contradicted
                    },
                    evidence: format!("local object {object} has type {}", kind.trim()),
                })
            }
            _ => Ok(Finding {
                verdict: Verdict::NotCheckable,
                evidence: format!("{hash} is ambiguous across {} local objects", objects.len()),
            }),
        }
    }

    fn file(&self, path: &str) -> Result<Finding, String> {
        let head = self.git(&["rev-parse", "--verify", "HEAD^{commit}"])?;
        if !head.status.success() {
            return Err(
                "HEAD does not resolve to a readable commit; file presence is unknown".into(),
            );
        }
        let object = format!("HEAD:{path}");
        let output = self.git(&["cat-file", "-t", &object])?;
        if output.status.success() {
            let kind = String::from_utf8_lossy(&output.stdout);
            Ok(Finding {
                verdict: if kind.trim() == "blob" {
                    Verdict::Confirmed
                } else {
                    Verdict::Contradicted
                },
                evidence: format!("{object} has type {}; checks presence only", kind.trim()),
            })
        } else {
            // ls-tree distinguishes an absent entry from unreadable object data.
            let listing = self.git(&["ls-tree", "-z", "--full-tree", "HEAD", "--", path])?;
            let text = successful_text(listing)?;
            if text.is_empty() {
                Ok(Finding {
                    verdict: Verdict::Contradicted,
                    evidence: format!("no file entry at {object}"),
                })
            } else {
                Err(format!("cannot read object at {object}"))
            }
        }
    }

    /// The cleanliness check, with `before_status` run after the snapshot is prepared and just
    /// before status reads the worktree, so tests can change the repository in that window.
    fn clean_tree_with(&self, before_status: impl FnOnce()) -> Result<Finding, String> {
        let inputs = self.snapshot_inputs()?;
        let directory =
            tempfile::tempdir().map_err(|e| format!("cannot snapshot Git evidence: {e}"))?;
        // Status would list the snapshot's own files as untracked changes if the temporary directory
        // were inside the checked worktree, so refuse rather than contradict a clean tree.
        let toplevel = self.git(&["rev-parse", "--show-toplevel"])?;
        if toplevel.status.success() {
            let toplevel = successful_text(toplevel)?;
            let toplevel =
                fs::canonicalize(toplevel.trim_end_matches('\n')).map_err(snapshot_error)?;
            let snapshot = fs::canonicalize(directory.path()).map_err(snapshot_error)?;
            if snapshot.starts_with(&toplevel) {
                return Err(
                    "the temporary directory is inside the working tree; point TMPDIR (TMP or TEMP on Windows) outside it"
                        .into(),
                );
            }
        }
        let snapshot = Self {
            path: self.path.clone(),
            git_dir: Some(directory.path().to_owned()),
            clean_tree: std::cell::OnceCell::new(),
        };
        self.prepare_status_snapshot(&snapshot, &inputs)?;
        // Hidden entries and submodules are found in the private copy, after it is made, because
        // that copy is the index status reads: checking the live index first would let a flag set
        // between the check and the copy go unseen.
        snapshot.check_index_visibility()?;

        before_status();
        let output = snapshot.git(&[
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])?;
        let status = successful_text(output)?;
        // The snapshot rule (SPEC.md, working-tree cleanliness): every input recorded from the live
        // repository is recorded again after status, and any difference is not checkable.
        inputs.unchanged_since(&self.snapshot_inputs()?)?;
        Ok(if status.is_empty() {
            Finding {
                verdict: Verdict::Confirmed,
                evidence: "git status --porcelain=v1 --untracked-files=all --ignore-submodules=none returned no changes using a private index and sanitized configuration; ignored files excluded".into(),
            }
        } else {
            Finding {
                verdict: Verdict::Contradicted,
                evidence: format!("git status reports changes: {}", status.trim_end()),
            }
        })
    }

    fn git_path(&self, name: &str) -> Result<PathBuf, String> {
        let path = successful_text(self.git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            name,
        ])?)?;
        Ok(PathBuf::from(
            path.strip_suffix('\n').ok_or("missing Git path")?,
        ))
    }

    /// HEAD as the status snapshot records it: the commit it resolves to, or an unborn branch.
    fn snapshot_head(&self) -> Result<String, String> {
        let head = self.git(&["rev-parse", "--verify", "HEAD"])?;
        if head.status.success() {
            successful_text(head)
        } else {
            // An unborn branch has no committed tree, but its files can still
            // be inspected. Other HEAD errors remain unavailable evidence.
            successful_text(self.git(&["symbolic-ref", "HEAD"])?)?;
            Ok("ref: refs/heads/unborn\n".to_owned())
        }
    }

    /// Records every input the status snapshot takes from the live repository. Files are stamped
    /// before they are copied, so a change during the copy also shows in the later comparison.
    fn snapshot_inputs(&self) -> Result<SnapshotInputs, String> {
        let head = self.snapshot_head()?;
        let config = successful_text(self.git(&["config", "--null", "--list", "--includes"])?)?;
        // Reject unsupported configuration before any Git metadata file is read.
        reject_unsupported_config(&config)?;
        let mut files = Vec::new();
        for name in ["index", "info/exclude", "info/attributes"] {
            let source = self.git_path(name)?;
            let stamp = file_stamp(&source)?;
            files.push(SnapshotFile {
                name: name.to_owned(),
                source,
                stamp,
            });
        }
        Ok(SnapshotInputs {
            head,
            config,
            files,
        })
    }

    fn prepare_status_snapshot(
        &self,
        snapshot: &Self,
        inputs: &SnapshotInputs,
    ) -> Result<(), String> {
        let directory = snapshot
            .git_dir
            .as_ref()
            .ok_or("missing snapshot directory")?;
        fs::create_dir_all(directory.join("objects/info")).map_err(snapshot_error)?;
        fs::create_dir_all(directory.join("refs")).map_err(snapshot_error)?;
        fs::create_dir_all(directory.join("info")).map_err(snapshot_error)?;
        let objects = self.git_path("objects")?;
        let objects = objects.to_str().ok_or("non-UTF-8 object directory")?;
        if objects.contains(['\n', '\r']) {
            return Err("object directory cannot be represented in an alternates file".into());
        }
        fs::write(
            directory.join("objects/info/alternates"),
            format!("{objects}\n"),
        )
        .map_err(snapshot_error)?;
        fs::write(directory.join("HEAD"), &inputs.head).map_err(snapshot_error)?;

        // git-config(1) --null --list resolves includes in the original repo.
        // Copy only data settings used for content and path comparisons. Never
        // copy includes, filters, hooks, monitors or repository-location keys.
        // convert.c read_convert_config reads filters from the status process's
        // config, so a preflight on the live config alone cannot prevent races.
        let config = &inputs.config;
        let target = directory.join("config");
        let target = target.to_str().ok_or("non-UTF-8 snapshot directory")?;
        for entry in config.split_terminator('\0') {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            if matches!(
                key,
                "core.repositoryformatversion"
                    | "extensions.objectformat"
                    | "core.filemode"
                    | "core.symlinks"
                    | "core.ignorecase"
                    | "core.precomposeunicode"
                    | "core.autocrlf"
                    | "core.eol"
                    | "core.safecrlf"
                    | "core.checkroundtripencoding"
                    | "core.attributesfile"
                    | "core.excludesfile"
            ) {
                successful_text(self.git(&["config", "--file", target, "--add", key, value])?)?;
            }
        }

        // The configuration was accepted when the inputs were recorded, so a check that cannot
        // succeed never reads these files.
        //
        // There is no size or time limit on these copies. Git reads the same files in full for any
        // status, and a cap would be an arbitrary number that turns a large real index into a false
        // "not checkable".
        for file in &inputs.files {
            copy_optional(&file.source, &directory.join(&file.name))?;
        }
        // A split index names its shared part by the hash of that part's contents, so the stamped
        // index pins it. The name is read from the private copy: Git would open the live index by
        // path, where a pipe would block it.
        let index = match fs::File::open(directory.join("index")) {
            Ok(file) => {
                let length = file.metadata().map_err(snapshot_error)?.len();
                Some((std::io::BufReader::new(file), length))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(snapshot_error(error)),
        };
        let sha256 = inputs.config.split_terminator('\0').any(|entry| {
            entry.split_once('\n').is_some_and(|(key, value)| {
                key == "extensions.objectformat" && value.eq_ignore_ascii_case("sha256")
            })
        });
        if let Some(name) = index
            .map(|(index, length)| shared_index_name(index, length, if sha256 { 32 } else { 20 }))
            .transpose()?
            .flatten()
        {
            copy_with_mtime(&self.git_path(&name)?, &directory.join(&name))
                .map_err(snapshot_error)?;
        }
        Ok(())
    }

    fn check_index_visibility(&self) -> Result<(), String> {
        let stages = successful_text(self.git(&["ls-files", "--stage", "-z"])?)?;
        if stages
            .split_terminator('\0')
            .any(|entry| entry.starts_with("160000 "))
        {
            return Err("working-tree cleanliness inside submodules is not checkable".into());
        }
        let entries = successful_text(self.git(&["ls-files", "-v", "-z"])?)?;
        if entries.split_terminator('\0').any(|entry| {
            entry
                .as_bytes()
                .first()
                .is_some_and(|tag| tag.is_ascii_lowercase() || *tag == b'S')
        }) {
            return Err("index has assume-unchanged or skip-worktree entries; working-tree cleanliness is not checkable".into());
        }

        Ok(())
    }
}

/// The file name of the shared index that a split index links to, read from the index's `link`
/// extension, or `None` for an index that is not split. The layout follows gitformat-index(5) for
/// versions 2 to 4: a header, the entries, then extensions up to the trailing checksum.
fn shared_index_name(
    index: impl std::io::BufRead,
    length: u64,
    hash_len: usize,
) -> Result<Option<String>, String> {
    use std::io::{BufRead, Read};
    // The file is streamed, never held whole: only one path and the link id are buffered.
    let invalid = || "cannot snapshot Git evidence: unreadable index file".to_owned();
    let end = length.checked_sub(hash_len as u64).ok_or_else(invalid)?;
    let mut index = index.take(end);
    fn read(index: &mut impl Read, count: usize) -> Result<Vec<u8>, String> {
        let mut buffer = vec![0; count];
        index
            .read_exact(&mut buffer)
            .map_err(|_| "cannot snapshot Git evidence: unreadable index file".to_owned())?;
        Ok(buffer)
    }
    let number = |bytes: &[u8]| {
        bytes
            .iter()
            .fold(0, |value, &byte| (value << 8) | u64::from(byte))
    };
    let header = read(&mut index, 12)?;
    if &header[..4] != b"DIRC" {
        return Err(invalid());
    }
    let version = number(&header[4..8]);
    if !(2..=4).contains(&version) {
        return Err(format!(
            "index version {version} is not supported by cleanliness snapshots"
        ));
    }
    let mut path = Vec::new();
    for _ in 0..number(&header[8..12]) {
        // Times, device, inode, mode, owner, group and size take 40 bytes before the object id.
        let mut fixed = 40 + hash_len + 2;
        let flags = number(&read(&mut index, fixed)?[fixed - 2..]);
        if flags & 0x4000 != 0 {
            if version < 3 {
                return Err(invalid());
            }
            read(&mut index, 2)?;
            fixed += 2;
        }
        if version == 4 {
            // A varint count of bytes to drop from the previous path, then the rest of the path.
            while read(&mut index, 1)?[0] & 0x80 != 0 {}
        }
        path.clear();
        let name_len = index.read_until(0, &mut path).map_err(|_| invalid())?;
        if path.last() != Some(&0) {
            return Err(invalid());
        }
        if version != 4 {
            // The path is padded with 1 to 8 NUL bytes to a multiple of eight bytes.
            let entry = (fixed + name_len - 1 + 8) & !7;
            read(&mut index, entry - fixed - name_len)?;
        }
    }
    while index.limit() > 0 {
        let header = read(&mut index, 8)?;
        let size = number(&header[4..]);
        if size > index.limit() {
            return Err(invalid());
        }
        if &header[..4] == b"link" {
            if size < hash_len as u64 {
                return Err(invalid());
            }
            let id = read(&mut index, hash_len)?;
            // read-cache.c: a null base id means the index has no shared part.
            if id.iter().all(|&byte| byte == 0) {
                return Ok(None);
            }
            let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
            return Ok(Some(format!("sharedindex.{hex}")));
        }
        let skipped = std::io::copy(&mut (&mut index).take(size), &mut std::io::sink())
            .map_err(|_| invalid())?;
        if skipped != size {
            return Err(invalid());
        }
    }
    Ok(None)
}

/// Configuration that rules out a cleanliness snapshot: clean or process filters, which the status
/// process would run, and repository extensions the snapshot cannot reproduce.
fn reject_unsupported_config(config: &str) -> Result<(), String> {
    for entry in config.split_terminator('\0') {
        let key = entry.split_once('\n').map_or(entry, |(key, _)| key);
        if key.starts_with("filter.") && (key.ends_with(".clean") || key.ends_with(".process")) {
            return Err(
                "configured clean or process filters prevent a safe working-tree check".into(),
            );
        }
        if key.starts_with("extensions.")
            && key != "extensions.objectformat"
            && key != "extensions.worktreeconfig"
        {
            return Err(format!(
                "repository extension {key} is not supported by cleanliness snapshots"
            ));
        }
    }
    Ok(())
}

fn successful_text(output: Output) -> Result<String, String> {
    if output.status.success() {
        String::from_utf8(output.stdout).map_err(|error| format!("invalid Git output: {error}"))
    } else {
        Err(format!(
            "Git evidence unavailable: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn snapshot_error(error: std::io::Error) -> String {
    format!("cannot snapshot Git evidence: {error}")
}

/// Opens Git metadata for reading only if the opened object is a regular file. Git reads the live
/// index and info files itself, but a pipe or device in their place could block the copy or feed it
/// without end. The type is checked on the handle, so a swap after any path check cannot pass, and
/// on Unix the open does not wait for a pipe's writer. Nonblocking mode does not affect reads from
/// regular files.
fn open_regular(source: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(source)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::other(format!(
            "{} is not a regular file",
            source.display()
        )))
    }
}

/// Copies a file into the status snapshot with its modification time. Git compares the contents of an
/// index entry that is not older than the index file ("racily clean") and trusts its stat data
/// otherwise; a copy stamped with the current time would be newer than its entries, so a same-size edit
/// in the same timestamp tick as the last index write would look clean.
///
/// The copy is a new private file written through one handle that then sets the time. It does not
/// take the source's permissions as `fs::copy` would, because reopening a copy of a read-only
/// index or info file for writing fails for an unprivileged user.
fn copy_with_mtime(source: &Path, destination: &Path) -> std::io::Result<()> {
    let mut input = open_regular(source)?;
    let modified = input.metadata()?.modified()?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut output = options.open(destination)?;
    std::io::copy(&mut input, &mut output)?;
    output.set_modified(modified)
}

fn copy_optional(source: &Path, destination: &Path) -> Result<(), String> {
    match copy_with_mtime(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(snapshot_error(error)),
    }
}

/// Everything the status snapshot records from the live repository: the commit HEAD names, the
/// configuration listing it filters, and the Git metadata files it copies with their stamps.
/// Inputs that status reads live at status time (worktree files, their .gitignore and
/// .gitattributes, the files named by core.excludesFile and core.attributesFile, and objects, which
/// never change once written) are not recorded, so they cannot go stale.
#[derive(PartialEq)]
struct SnapshotInputs {
    head: String,
    config: String,
    files: Vec<SnapshotFile>,
}

#[derive(PartialEq)]
struct SnapshotFile {
    name: String,
    source: PathBuf,
    stamp: Option<FileStamp>,
}

impl SnapshotInputs {
    /// Compares the inputs recorded before the snapshot with those recorded after status. A change
    /// that is undone between the two recordings leaves equal stamps and is not detected.
    fn unchanged_since(&self, later: &Self) -> Result<(), String> {
        let changed = |input: &str| Err(format!("{input} changed during the working-tree check"));
        if self.files.len() != later.files.len() {
            return changed("repository index");
        }
        for (before, after) in self.files.iter().zip(&later.files) {
            if before != after {
                return changed(if before.name == "index" {
                    "repository index"
                } else {
                    &before.name
                });
            }
        }
        if self.head != later.head {
            return changed("HEAD");
        }
        if self.config != later.config {
            return changed("configuration");
        }
        Ok(())
    }
}

#[derive(PartialEq)]
struct FileStamp {
    length: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn file_stamp(path: &Path) -> Result<Option<FileStamp>, String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect Git metadata: {error}")),
    };
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(Some(FileStamp {
        length: metadata.len(),
        modified: metadata.modified().map_err(snapshot_error)?,
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    }))
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    fn fixture_git(directory: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    /// A committed fixture with an untracked `notes.log` that info/exclude hides, and a second
    /// commit that HEAD can be moved to without touching the index.
    fn fixture() -> (tempfile::TempDir, Repository) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        fixture_git(path, &["init", "--initial-branch=main"]);
        fixture_git(path, &["config", "user.name", "Fixture"]);
        fixture_git(path, &["config", "user.email", "fixture@example.invalid"]);
        fixture_git(path, &["config", "commit.gpgsign", "false"]);
        fs::write(path.join("tracked.txt"), "first\n").unwrap();
        fixture_git(path, &["add", "tracked.txt"]);
        fixture_git(path, &["commit", "-m", "First"]);
        fs::write(path.join("tracked.txt"), "second\n").unwrap();
        fixture_git(path, &["commit", "-am", "Second"]);
        fixture_git(path, &["tag", "second"]);
        fixture_git(path, &["reset", "--hard", "HEAD~1"]);
        fs::write(path.join(".git/info/exclude"), "*.log\n").unwrap();
        fs::write(path.join(".git/info/attributes"), "*.txt -text\n").unwrap();
        fs::write(path.join("notes.log"), "untracked\n").unwrap();
        let repository = Repository::open(path.to_owned()).unwrap();
        (directory, repository)
    }

    /// The shared index name read from the index file matches the one Git reports, for every index
    /// version and both object formats, and an index that is not split names none.
    #[test]
    fn shared_index_names_match_git_for_every_index_version() {
        for (format, hash_len) in [("sha1", 20), ("sha256", 32)] {
            for version in ["2", "3", "4"] {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path();
                fixture_git(path, &["init", &format!("--object-format={format}")]);
                fs::write(path.join("a.txt"), "a\n").unwrap();
                fs::create_dir(path.join("dir")).unwrap();
                fs::write(path.join("dir/b.txt"), "b\n").unwrap();
                fixture_git(path, &["add", "a.txt", "dir/b.txt"]);
                // Intent-to-add entries carry the extended flags that version 3 exists for; Git
                // writes at least version 3 for them, so version 2 goes without.
                if version != "2" {
                    fs::write(path.join("dir/c.txt"), "c\n").unwrap();
                    fixture_git(path, &["add", "--intent-to-add", "dir/c.txt"]);
                }
                fixture_git(path, &["update-index", "--index-version", version]);
                let index = || fs::read(path.join(".git/index")).unwrap();
                assert_eq!(index()[7].to_string(), version, "{format} index version");
                assert_eq!(
                    shared_index_name(&index()[..], index().len() as u64, hash_len),
                    Ok(None),
                    "{format} v{version}"
                );

                fixture_git(path, &["update-index", "--split-index"]);
                fs::write(path.join("a.txt"), "changed\n").unwrap();
                fixture_git(path, &["add", "a.txt"]);
                let output = Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args(["rev-parse", "--shared-index-path"])
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap();
                let reported = String::from_utf8(output.stdout).unwrap();
                let reported = Path::new(reported.trim())
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(reported.starts_with("sharedindex."), "{format} v{version}");
                assert_eq!(
                    shared_index_name(&index()[..], index().len() as u64, hash_len),
                    Ok(Some(reported.to_owned())),
                    "{format} v{version}"
                );
                let mut truncated = index();
                truncated.truncate(truncated.len() - hash_len - 3);
                assert!(
                    shared_index_name(&truncated[..], truncated.len() as u64, hash_len).is_err(),
                    "{format} v{version}"
                );
            }
        }
    }

    /// The snapshot rule: every input recorded from the live repository is compared again after
    /// status, and a change to any of them makes the check not checkable. Each case changes one
    /// input in the window between the snapshot and status.
    #[test]
    fn inputs_changed_between_snapshot_and_status_are_not_checkable() {
        let (_directory, repository) = fixture();
        let verdict = repository.clean_tree_with(|| {}).unwrap().verdict;
        assert!(matches!(verdict, Verdict::Confirmed));
        type Change = fn(&Path);
        let cases: [(&str, Change); 5] = [
            // The live rules now show notes.log, which the copied rules still hide.
            ("info/exclude", |path| {
                fs::write(path.join(".git/info/exclude"), "").unwrap()
            }),
            ("info/attributes", |path| {
                fs::write(path.join(".git/info/attributes"), "*.txt text\n").unwrap()
            }),
            ("configuration", |path| {
                fixture_git(path, &["config", "core.autocrlf", "true"])
            }),
            // update-ref moves HEAD without touching the index or the worktree.
            ("HEAD", |path| {
                fixture_git(path, &["update-ref", "HEAD", "second"])
            }),
            ("repository index", |path| {
                fixture_git(path, &["update-index", "--chmod=+x", "tracked.txt"])
            }),
        ];
        for (input, change) in cases {
            let (directory, repository) = fixture();
            let result = repository.clean_tree_with(|| change(directory.path()));
            let error = result
                .err()
                .unwrap_or_else(|| panic!("{input}: change not detected"));
            assert!(
                error.contains(&format!("{input} changed during the working-tree check")),
                "{input}: {error}"
            );
        }
    }

    /// A read-only source (an index or info file with mode 0444) must still give a private copy that
    /// the snapshot can stamp, and the copy keeps the source's modification time. Root bypasses the
    /// permission check, so the destination's mode is asserted directly.
    #[test]
    fn copies_of_read_only_files_stay_writable_and_keep_their_time() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("index");
        let destination = directory.path().join("copy");
        fs::write(&source, "fixture").unwrap();
        let modified =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).unwrap();

        copy_with_mtime(&source, &destination).unwrap();

        let metadata = fs::metadata(&destination).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "fixture");
        assert_eq!(metadata.modified().unwrap(), modified);
        assert!(!metadata.permissions().readonly());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
    }

    /// Git metadata that is not a regular file, such as an index linked to a device, is refused
    /// instead of copied: a device or pipe can block the copy or feed it without end.
    /// A pipe put in place of Git metadata must be refused without waiting for a writer, so the
    /// type check is bound to the opened handle and a swap after any earlier path check cannot block.
    /// The open runs on a thread so that a regression fails the test instead of hanging it.
    #[cfg(unix)]
    #[test]
    fn pipes_are_refused_without_blocking() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("index");
        let path = std::ffi::CString::new(source.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(open_regular(&source).map(|_| ())));
        let error = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("opening a pipe blocked")
            .unwrap_err();
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_sources_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("index");
        std::os::unix::fs::symlink("/dev/null", &source).unwrap();
        let destination = directory.path().join("copy");
        let error = copy_optional(&source, &destination).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
        assert!(!destination.exists());
        let directory_source = directory.path().join("info");
        fs::create_dir(&directory_source).unwrap();
        let error = copy_optional(&directory_source, &directory.path().join("copy2")).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }
}
