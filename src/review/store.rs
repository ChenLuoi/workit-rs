use super::{Subject, target::Target};
use crate::{
    git::{bytes, check_root, check_tree_repository, git, git_path},
    tasks::git_record,
    tool::Tool,
    workspace::{Workspace, child, name_ok},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    created: String,
    project: String,
    task: Option<String>,
    agent: Tool,
    target: Target,
}

fn check_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 9 && id.starts_with('r') && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid review ID {id:?}"
    );
    Ok(())
}

impl Record {
    fn pins(&self) -> Result<Vec<(&str, &str)>> {
        let pins = match &self.target {
            Target::Commit { sha } => vec![("head", sha.as_str())],
            Target::Branch { head, base } => {
                vec![("head", head.sha.as_str()), ("base", base.sha.as_str())]
            }
            Target::Live => bail!("a live review cannot have a retained record"),
        };
        for (_, sha) in &pins {
            ensure!(
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid recorded review SHA"
            );
        }
        Ok(pins)
    }
}

impl Workspace {
    fn reviews_state(&self) -> Result<PathBuf> {
        child(&child(&self.0, ".wk")?, "reviews")
    }

    fn review_tree(&self, project: &str, id: &str) -> Result<PathBuf> {
        name_ok(project)?;
        check_id(id)?;
        child(&child(&child(&self.0, "reviews")?, project)?, id)
    }

    fn review_record(&self, id: &str) -> Result<(PathBuf, Record)> {
        check_id(id)?;
        let path = child(&self.reviews_state()?, &format!("{id}.yaml"))?;
        let data = fs::read_to_string(&path).with_context(|| format!("cannot read review {id}"))?;
        let record: Record =
            serde_saphyr::from_str(&data).with_context(|| format!("invalid review {id}"))?;
        name_ok(&record.project)?;
        record.pins()?;
        Ok((path, record))
    }

    fn records(&self) -> Result<Vec<(String, Record)>> {
        let dir = self.reviews_state()?;
        let mut records = Vec::new();
        if dir.try_exists()? {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let file = entry.file_name();
                if let Some(id) = file.to_str().and_then(|s| s.strip_suffix(".yaml")) {
                    records.push((id.into(), self.review_record(id)?.1));
                }
            }
        }
        records.sort_by(|a, b| (&a.1.created, &a.0).cmp(&(&b.1.created, &b.0)));
        Ok(records)
    }

    pub(crate) fn check_project_reviews(&self, project: &str) -> Result<()> {
        if let Some((id, _)) = self
            .records()?
            .into_iter()
            .find(|(_, r)| r.project == project)
        {
            bail!(
                "{project} has retained review {id}; discard it with wk review --remove {id} first"
            );
        }
        Ok(())
    }

    pub(super) fn list_reviews(&self, project: Option<&str>) -> Result<()> {
        if let Some(name) = project {
            ensure!(
                self.config()?.projects.contains_key(name),
                "unknown project {name}"
            );
        }
        println!("ID\tCreated\tProject\tTask\tAgent\tTarget");
        for (id, record) in self.records()? {
            if project.is_some_and(|p| p != record.project) {
                continue;
            }
            let tree = self.review_tree(&record.project, &id)?;
            let state = if tree.try_exists()? {
                ""
            } else {
                " [directory missing]"
            };
            println!(
                "{id}\t{}\t{}\t{}\t{}\t{}{state}",
                record.created,
                record.project,
                record.task.as_deref().unwrap_or("-"),
                record.agent,
                record.target
            );
        }
        Ok(())
    }

    fn review_repo(&self, project: &str) -> Result<PathBuf> {
        let spec = self
            .config()?
            .projects
            .remove(project)
            .with_context(|| format!("unregistered project {project}"))?;
        self.verify_clean_repo(project, &spec)
    }

    pub(super) fn retained_review_path(&self, id: &str) -> Result<PathBuf> {
        let (_, record) = self.review_record(id)?;
        let tree = self.review_tree(&record.project, id)?;
        ensure!(
            tree.is_dir(),
            "review directory missing: {}",
            tree.display()
        );
        verify_registration(&self.review_repo(&record.project)?, &tree, id)?;
        Ok(tree)
    }

    pub(super) fn create_review(
        &self,
        repo: &Path,
        subject: &Subject,
        target: &Target,
        agent: Tool,
    ) -> Result<PathBuf> {
        let state = self.reviews_state()?;
        fs::create_dir_all(&state)?;
        crate::templates::install_review_ignore(&self.0)?;
        let record = Record {
            created: Local::now().to_rfc3339(),
            project: subject.project.name.clone(),
            task: subject.task.as_ref().map(|t| t.name.clone()),
            agent,
            target: target.clone(),
        };
        let pins = record.pins()?;
        // Publish a complete receipt before creating any Git resources. A retry of
        // --remove can then address just this review after an interruption.
        let mut receipt = tempfile::Builder::new()
            .prefix("r")
            .rand_bytes(8)
            .tempfile_in(state.parent().context("missing state directory")?)?;
        let id = receipt
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let tree = self.review_tree(&record.project, &id)?;
        ensure!(
            !tree.try_exists()? && !admin_dir(repo, &id)?.try_exists()?,
            "review ID already in use; retry"
        );
        let refs = format!("refs/wk/reviews/{id}/");
        ensure!(
            git(
                repo,
                &["for-each-ref", "--count=1", "--format=%(refname)", &refs]
            )?
            .is_empty(),
            "review refs already exist; retry"
        );
        fs::create_dir_all(tree.parent().unwrap())?;
        let record_file = child(&state, &format!("{id}.yaml"))?;
        receipt.write_all(serde_saphyr::to_string(&record)?.as_bytes())?;
        receipt.as_file().sync_all()?;
        receipt.persist_noclobber(&record_file)?;
        let prepare = || -> Result<()> {
            for (key, sha) in &pins {
                git(repo, &["update-ref", &format!("{refs}{key}"), sha, ""])?;
            }
            let path = git_path(&tree)?;
            git(
                repo,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--lock",
                    "--reason",
                    &format!("wk review {id}"),
                    "--",
                    &path,
                    pins[0].1,
                ],
            )?;
            let admin = admin_dir(repo, &id)?;
            // This identity survives branch switches and user edits. A replacement
            // worktree of the same repository and name gets a fresh Git admin dir.
            fs::write(child(&admin, "wk-review")?, &id)?;
            git(repo, &["worktree", "unlock", "--", &path])?;
            Ok(())
        };
        if let Err(error) = prepare() {
            if let Err(cleanup) = self.discard_review(&id, &record, &record_file) {
                bail!(
                    "prepare review {id}: {error:#}; cleanup: {cleanup:#}; retry wk review --remove {id}"
                );
            }
            return Err(error);
        }
        println!("Review {id}");
        Ok(tree)
    }

    pub(super) fn remove_review(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let (file, record) = self.review_record(id)?;
        self.discard_review(id, &record, &file)?;
        println!("Removed review {id}");
        Ok(())
    }

    fn discard_review(&self, id: &str, record: &Record, file: &Path) -> Result<()> {
        let tree = self.review_tree(&record.project, id)?;
        if self.repo(&record.project)?.try_exists()? {
            let repo = self.review_repo(&record.project)?;
            if verify_registration(&repo, &tree, id)? {
                git(
                    &repo,
                    &[
                        "worktree",
                        "remove",
                        "--force",
                        "--force",
                        "--",
                        &git_path(&tree)?,
                    ],
                )?;
            }
            for (key, sha) in record.pins()? {
                let reference = format!("refs/wk/reviews/{id}/{key}");
                if !git(
                    &repo,
                    &["for-each-ref", "--format=%(objectname)", &reference],
                )?
                .is_empty()
                {
                    git(&repo, &["update-ref", "--no-deref", "-d", &reference, sha])?;
                }
            }
        } else {
            ensure!(
                !tree.try_exists()?,
                "reference clone missing; cannot verify ownership of {}",
                tree.display()
            );
        }
        fs::remove_file(file)?;
        Ok(())
    }
}

fn admin_dir(repo: &Path, id: &str) -> Result<PathBuf> {
    child(&child(&child(repo, ".git")?, "worktrees")?, id)
}

// A missing checkout can still have a stale registration. Git's forward and
// reverse links and the review identity must agree before detaching either.
fn verify_registration(repo: &Path, tree: &Path, id: &str) -> Result<bool> {
    let listing = bytes(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let admin = admin_dir(repo, id)?;
    let Some(row) = git_record(&listing, tree)? else {
        ensure!(
            !tree.try_exists()? && !admin.try_exists()?,
            "review {id} path or registration was replaced or moved: {}",
            tree.display()
        );
        return Ok(false);
    };
    let marker = child(&admin, "wk-review")?;
    let owned = match fs::read_to_string(marker) {
        Ok(owner) => owner == id,
        Err(e) if e.kind() == ErrorKind::NotFound => row
            .split(|b| *b == 0)
            .any(|f| f == format!("locked wk review {id}").as_bytes()),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        owned,
        "worktree registration no longer belongs to review {id}"
    );
    let backlink = fs::read_to_string(child(&admin, "gitdir")?)?;
    let back = Path::new(backlink.trim_end_matches(['\r', '\n']));
    let expected = tree.join(".git");
    if tree.try_exists()? {
        ensure!(
            child(tree, ".git")?.is_file(),
            "review directory was replaced: {}",
            tree.display()
        );
        check_root(tree)?;
        check_tree_repository(repo, tree)?;
        let actual = PathBuf::from(git(tree, &["rev-parse", "--absolute-git-dir"])?);
        ensure!(
            actual.canonicalize()? == admin.canonicalize()?
                && admin.join(back).canonicalize()? == expected.canonicalize()?,
            "review worktree identity differs at {}",
            tree.display()
        );
    } else {
        // Normalize a relative gitdir backlink without requiring the deleted tree.
        let mut normalized = PathBuf::new();
        for component in admin.join(back).components() {
            if component == std::path::Component::ParentDir {
                ensure!(normalized.pop(), "invalid worktree backlink");
            } else {
                normalized.push(component.as_os_str());
            }
        }
        ensure!(
            git_path(&normalized)? == git_path(&expected)?,
            "Git registration for {id} points elsewhere"
        );
    }
    Ok(true)
}
