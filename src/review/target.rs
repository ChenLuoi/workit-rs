use super::{Subject, TaskMember};
use crate::{
    git::{
        branch_exists, bytes, check_root, check_tree_repository, git, is_ancestor, ref_exists,
        resolve_base,
    },
    prompt,
    tasks::{check_task_git_dir, git_record},
    workspace::{Workspace, child, validate_base},
};
use anyhow::{Context, Result, bail, ensure};
use inquire::Select;
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs,
    path::{Path, PathBuf},
};

pub(super) enum Selection {
    Live,
    Commit(String),
    Branch { head: String, base: String },
    ChooseCommit,
    ChooseBranch,
}

impl Selection {
    pub fn needs_picker(&self) -> bool {
        matches!(self, Self::ChooseCommit | Self::ChooseBranch)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Revision {
    pub name: String,
    pub sha: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Target {
    Live,
    Commit { sha: String },
    Branch { head: Revision, base: Revision },
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Live => write!(f, "uncommitted changes"),
            Self::Commit { sha } => write!(f, "commit {sha}"),
            Self::Branch { head, base } => write!(
                f,
                "{} ({}) against {} ({})",
                head.name, head.sha, base.name, base.sha
            ),
        }
    }
}

fn oid_prefix(s: &str) -> bool {
    (4..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn branch_ref(branch: &str) -> String {
    if branch.starts_with("refs/") {
        branch.into()
    } else if branch.starts_with("origin/") {
        format!("refs/remotes/{branch}")
    } else {
        format!("refs/heads/{branch}")
    }
}

impl TaskMember {
    fn base(&self, repo: &Path) -> Result<Revision> {
        let name = &self.member.base;
        let explicit_branch = name.starts_with("origin/")
            || name.starts_with("refs/remotes/")
            || name.starts_with("refs/heads/");
        let pinned_sha =
            oid_prefix(name) && self.member.commit.starts_with(&name.to_ascii_lowercase());
        let tracks_branch = explicit_branch
            || (!pinned_sha
                && !name.starts_with("refs/")
                && !ref_exists(repo, &format!("refs/tags/{name}"))?
                && branch_exists(repo, name)?);
        let sha = if tracks_branch {
            resolve_base(repo, &branch_ref(name))?
        } else {
            self.member.commit.clone()
        };
        Ok(Revision {
            name: name.clone(),
            sha,
        })
    }

    fn head(&self, repo: &Path) -> Result<Revision> {
        Ok(Revision {
            name: self.name.clone(),
            sha: resolve_base(repo, &format!("refs/heads/{}", self.name))?,
        })
    }
}

fn project_branches(repo: &Path) -> Result<Vec<String>> {
    let listing = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(symref)%09%(refname)",
            "refs/heads/",
            "refs/remotes/origin/",
        ],
    )?;
    let mut branches = Vec::new();
    for line in listing.lines() {
        if let Some(reference) = line.strip_prefix('\t') {
            let name = reference
                .strip_prefix("refs/heads/")
                .filter(|n| !n.starts_with("origin/") && !n.starts_with("refs/"))
                .or_else(|| reference.strip_prefix("refs/remotes/"))
                .unwrap_or(reference);
            branches.push(name.into());
        }
    }
    ensure!(
        !branches.is_empty(),
        "no local or origin branches to review"
    );
    Ok(branches)
}

fn branch_tip(repo: &Path, name: &str) -> Result<String> {
    let reference = branch_ref(name);
    ensure!(
        reference.starts_with("refs/heads/") || reference.starts_with("refs/remotes/"),
        "expected a source branch, got {name}"
    );
    git(repo, &["show-ref", "--verify", "--hash", "--", &reference])
        .with_context(|| format!("unknown source branch {name}"))
}

fn choose_commit(repo: &Path, tip: &str, base: Option<&str>) -> Result<String> {
    const PAGE: usize = 100;
    let mut skip = 0;
    loop {
        let offset = format!("--skip={skip}");
        let limit = format!("--max-count={}", PAGE + 1);
        let mut args = vec![
            "log",
            "--no-show-signature",
            "--no-decorate",
            "--color=never",
            "--format=%H %s",
            &limit,
            &offset,
            tip,
        ];
        if let Some(base) = base {
            args.extend(["--not", base]);
        }
        args.push("--");
        let log = String::from_utf8_lossy(&bytes(repo, &args)?).into_owned();
        let mut rows: Vec<_> = log.lines().take(PAGE).collect();
        ensure!(!rows.is_empty(), "no commits to review in this range");
        if log.lines().nth(PAGE).is_some() {
            rows.push("Older commits…");
        }
        let row = Select::new("Commit to review", rows)
            .with_help_message("Filter by SHA or subject; select Older commits to continue")
            .prompt()?;
        if let Some((sha, _)) = row.split_once(' ')
            && oid_prefix(sha)
        {
            return Ok(sha.into());
        }
        skip += PAGE;
    }
}

impl Subject {
    pub(super) fn choose_target_kind(&self) -> Result<Selection> {
        let mut choices = vec!["One commit", "Branch comparison"];
        if self.task.is_some() {
            choices = vec!["Uncommitted changes", "Task branch", "One commit"];
        }
        Ok(match Select::new("Review target", choices).prompt()? {
            "Uncommitted changes" => Selection::Live,
            "One commit" => Selection::ChooseCommit,
            _ => Selection::ChooseBranch,
        })
    }

    pub(super) fn pick_references(&self, repo: &Path, selection: Selection) -> Result<Selection> {
        if !selection.needs_picker() {
            return Ok(selection);
        }
        if let Some(task) = &self.task {
            return match selection {
                Selection::ChooseCommit => Ok(Selection::Commit(choose_commit(
                    repo,
                    &task.head(repo)?.sha,
                    Some(&task.base(repo)?.sha),
                )?)),
                _ => Ok(Selection::Branch {
                    head: task.name.clone(),
                    base: task.member.base.clone(),
                }),
            };
        }
        let mut branches = project_branches(repo)?;
        let head = prompt::branch("Source branch (head)", branches.clone())?;
        if matches!(selection, Selection::ChooseCommit) {
            return Ok(Selection::Commit(choose_commit(
                repo,
                &resolve_base(repo, &branch_ref(&head))?,
                None,
            )?));
        }
        branches.retain(|b| b != &head);
        ensure!(!branches.is_empty(), "no other branch to compare");
        if let Some(i) = branches.iter().position(|b| b == &self.project.base) {
            branches[..=i].rotate_right(1);
        }
        Ok(Selection::Branch {
            head,
            base: prompt::branch("Target branch (base)", branches)?,
        })
    }

    pub(super) fn member_directory(&self, ws: &Workspace, repo: &Path) -> Result<Option<PathBuf>> {
        let Some(task) = &self.task else {
            return Ok(None);
        };
        let root = ws.task_dir(&task.name)?;
        check_task_git_dir(&root)?;
        let tree = child(&root, &self.project.name)?;
        check_root(&tree)?;
        check_tree_repository(repo, &tree)?;
        let listing = bytes(repo, &["worktree", "list", "--porcelain", "-z"])?;
        ensure!(
            git_record(&listing, &tree)?.is_some(),
            "unregistered task member at {}",
            tree.display()
        );
        let branch = git(&tree, &["branch", "--show-current"])?;
        if branch != task.name {
            let admin = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"])?);
            let expected = format!("refs/heads/{}", task.name);
            let rebasing = branch.is_empty()
                && ["rebase-merge", "rebase-apply"].iter().any(|dir| {
                    fs::read_to_string(admin.join(dir).join("head-name"))
                        .is_ok_and(|name| name.trim_end() == expected)
                });
            ensure!(
                rebasing,
                "worktree at {} is not on task branch {}",
                tree.display(),
                task.name
            );
        }
        Ok(Some(tree))
    }

    pub(super) fn resolve(&self, repo: &Path, selection: Selection) -> Result<Target> {
        match selection {
            Selection::Live => Ok(Target::Live),
            Selection::Commit(input) => {
                ensure!(
                    oid_prefix(&input),
                    "--commit requires a full or abbreviated commit SHA"
                );
                let sha = resolve_base(repo, &input)?;
                ensure!(
                    sha.starts_with(&input.to_ascii_lowercase()),
                    "ambiguous commit SHA {input}"
                );
                if let Some(task) = &self.task {
                    ensure!(
                        is_ancestor(repo, &sha, &task.head(repo)?.sha)?
                            && !is_ancestor(repo, &sha, &task.base(repo)?.sha)?,
                        "commit {sha} is outside task {}; use project mode",
                        task.name
                    );
                }
                Ok(Target::Commit { sha })
            }
            Selection::Branch { head, base } => {
                validate_base(&head)?;
                validate_base(&base)?;
                let (head, base) = if let Some(task) = &self.task {
                    let saved = task.base(repo)?;
                    ensure!(
                        head == task.name || head == format!("refs/heads/{}", task.name),
                        "head must be task branch {}",
                        task.name
                    );
                    ensure!(
                        base == saved.name
                            || ((base == branch_ref(&saved.name) || oid_prefix(&base))
                                && resolve_base(repo, &base)? == saved.sha),
                        "base must match task baseline {}; use project mode",
                        saved.name
                    );
                    (task.head(repo)?, saved)
                } else {
                    let head_sha = branch_tip(repo, &head)?;
                    let base_sha = if !base.starts_with("refs/")
                        && !base.starts_with("origin/")
                        && branch_exists(repo, &base)?
                    {
                        branch_tip(repo, &base)?
                    } else {
                        resolve_base(repo, &base)?
                    };
                    (
                        Revision {
                            name: head,
                            sha: head_sha,
                        },
                        Revision {
                            name: base,
                            sha: base_sha,
                        },
                    )
                };
                git(repo, &["merge-base", &base.sha, &head.sha])
                    .context("the selected branches need a common ancestor")?;
                Ok(Target::Branch { head, base })
            }
            _ => bail!("missing review target"),
        }
    }
}
