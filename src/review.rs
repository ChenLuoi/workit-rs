mod launcher;
mod store;
mod target;

use crate::{
    git::{bytes, fetch_origin},
    prompt,
    tasks::{Member, Phase},
    tool::Tool,
    workspace::{Project, Workspace},
};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use inquire::{Confirm, Select};
use std::io::{self, Write};
use target::{Selection, Target};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    Task,
    Project,
}

#[derive(Args)]
pub struct ReviewOptions {
    /// Select the review source. In a terminal, omit options for the wizard.
    #[arg(long)]
    mode: Option<Mode>,
    /// Active task whose member is being reviewed.
    #[arg(long)]
    task: Option<String>,
    /// Registered project or task member. Also filters --list.
    #[arg(long)]
    project: Option<String>,
    /// Review one commit by full or abbreviated SHA.
    #[arg(long, conflicts_with_all = ["head", "base"])]
    commit: Option<String>,
    /// Source branch to review against --base.
    #[arg(long, requires = "base")]
    head: Option<String>,
    /// Target branch for --head.
    #[arg(long, requires = "head")]
    base: Option<String>,
    /// Refresh origin for the selected project before resolving references.
    #[arg(long)]
    fetch: bool,
    /// Enabled review harness. Required outside a terminal.
    #[arg(long, value_parser = Tool::review_parser())]
    agent: Option<Tool>,
    /// List retained review worktrees and their original targets.
    #[arg(long, conflicts_with_all = ["path", "remove", "mode", "task", "commit", "head", "base", "fetch", "agent"])]
    list: bool,
    /// Print the absolute path of a retained review.
    #[arg(long, value_name = "ID", conflicts_with_all = ["remove", "project", "mode", "task", "commit", "head", "base", "fetch", "agent"])]
    path: Option<String>,
    /// Discard a retained review, including edits and ignored files.
    #[arg(long, value_name = "ID", conflicts_with_all = ["project", "mode", "task", "commit", "head", "base", "fetch", "agent"])]
    remove: Option<String>,
}

#[derive(PartialEq, Eq)]
struct TaskMember {
    name: String,
    started: u64,
    member: Member,
}

#[derive(PartialEq, Eq)]
struct Subject {
    project: Project,
    task: Option<TaskMember>,
}

fn choose_name(label: &str, flag: &str, names: Vec<String>) -> Result<String> {
    ensure!(!names.is_empty(), "no available choices for {flag}");
    ensure!(prompt::interactive(), "specify {flag} outside a terminal");
    Ok(Select::new(label, names).prompt()?)
}

impl Workspace {
    fn review_subject(&self, task: Option<&str>, project: &str) -> Result<Subject> {
        let project = self
            .config()?
            .projects
            .remove(project)
            .with_context(|| format!("unknown project {project}"))?;
        let task = match task {
            Some(name) => {
                let mut record = self.active_index()?.into_task(name)?;
                ensure!(record.phase == Phase::Active, "task {name} is not active");
                let member = record
                    .projects
                    .remove(&project.name)
                    .with_context(|| format!("{} does not belong to {name}", project.name))?;
                Some(TaskMember {
                    name: name.into(),
                    started: record.started_at_unix_ms,
                    member,
                })
            }
            None => {
                self.local_config()?.require_projects([&project.name])?;
                None
            }
        };
        Ok(Subject { project, task })
    }

    fn choose_review_subject(&self, opts: &ReviewOptions) -> Result<Subject> {
        let mode = match opts.mode {
            Some(mode) => mode,
            None if opts.task.is_some() => Mode::Task,
            None if opts.project.is_some() => Mode::Project,
            None => {
                ensure!(
                    prompt::interactive(),
                    "specify --task or --project outside a terminal"
                );
                if Select::new("Review source", vec!["Task", "Project"])
                    .raw_prompt()?
                    .index
                    == 0
                {
                    Mode::Task
                } else {
                    Mode::Project
                }
            }
        };
        if mode == Mode::Project {
            ensure!(opts.task.is_none(), "--task conflicts with --mode project");
            let project = match &opts.project {
                Some(p) => p.clone(),
                None => {
                    let local = self.local_config()?;
                    let names = self
                        .config()?
                        .projects
                        .into_keys()
                        .filter(|p| local.includes(p))
                        .collect();
                    choose_name("Project to review", "--project", names)?
                }
            };
            return self.review_subject(None, &project);
        }
        let index = self.active_index()?;
        let task = match &opts.task {
            Some(name) => name.clone(),
            None => choose_name(
                "Task to review",
                "--task",
                index
                    .tasks
                    .iter()
                    .filter(|(_, t)| t.phase == Phase::Active)
                    .map(|(name, _)| name.clone())
                    .collect(),
            )?,
        };
        let record = index.into_task(&task)?;
        ensure!(record.phase == Phase::Active, "task {task} is not active");
        let project = match &opts.project {
            Some(p) => p.clone(),
            None => choose_name(
                "Task member to review",
                "--project",
                record.projects.into_keys().collect(),
            )?,
        };
        self.review_subject(Some(&task), &project)
    }

    pub fn review(&self, opts: ReviewOptions) -> Result<i32> {
        if opts.list {
            self.list_reviews(opts.project.as_deref())?;
            return Ok(0);
        }
        if let Some(id) = opts.path {
            println!("{}", self.retained_review_path(&id)?.display());
            return Ok(0);
        }
        if let Some(id) = opts.remove {
            self.remove_review(&id)?;
            return Ok(0);
        }
        ensure!(
            prompt::interactive() || opts.agent.is_some(),
            "specify --agent outside a terminal"
        );
        let subject = self.choose_review_subject(&opts)?;
        let task = subject.task.as_ref().map(|t| t.name.as_str());
        let name = &subject.project.name;
        let repo = self.verify_clean_repo(name, &subject.project)?;
        let selection = match (opts.commit, opts.head.zip(opts.base)) {
            (Some(sha), _) => Selection::Commit(sha),
            (_, Some((head, base))) => Selection::Branch { head, base },
            _ if opts.task.is_some() && opts.project.is_some() => Selection::Live,
            _ => {
                ensure!(
                    prompt::interactive(),
                    "specify --commit or both --head and --base"
                );
                subject.choose_target_kind()?
            }
        };
        let refresh = opts.fetch
            || (selection.needs_picker()
                && Confirm::new("Refresh origin before choosing references?")
                    .with_default(false)
                    .prompt()?);
        if refresh {
            let _lock = self.lock()?;
            fetch_origin(&self.verify_clean_repo(name, &subject.project)?, name)?;
        }
        let selection = subject.pick_references(&repo, selection)?;
        if matches!(selection, Selection::Live) {
            let tree = subject
                .member_directory(self, &repo)?
                .context("uncommitted reviews require a task member")?;
            let pending = bytes(
                &tree,
                &[
                    "--no-optional-locks",
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=normal",
                    "--ignore-submodules=none",
                ],
            )?;
            if pending.is_empty() {
                println!(
                    "No uncommitted changes in {}/{}",
                    task.unwrap_or_default(),
                    name
                );
                return Ok(0);
            }
        }
        let launcher = self.choose_launcher(opts.agent, true)?;
        let (dir, target) = {
            let _lock = self.lock()?;
            ensure!(
                subject == self.review_subject(task, name)?,
                "review project or task changed during selection; retry"
            );
            let repo = self.verify_clean_repo(name, &subject.project)?;
            let member_dir = subject.member_directory(self, &repo)?;
            let target = subject.resolve(&repo, selection)?;
            let dir = match &target {
                Target::Live => member_dir.context("uncommitted reviews require a task member")?,
                _ => self.create_review(&repo, &subject, &target, launcher.tool)?,
            };
            (dir, target)
        };
        println!("Reviewing {name}: {target}\n{}", dir.display());
        io::stdout().flush()?;
        launcher.launch_review(self, &dir, name, &target)
    }
}
