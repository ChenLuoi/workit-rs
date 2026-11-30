use super::target::Target;
use crate::{
    git::git,
    prompt,
    tool::{Launcher, Tool},
    workspace::Workspace,
};
use anyhow::{Result, bail};
use std::{
    path::Path,
    process::{Command, Stdio},
};

fn probe(mut command: Command, args: &[&str]) -> String {
    command
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

// Claude Code bundled the local /code-review skill starting with 2.1.147.
fn claude_local_review(version: &str) -> bool {
    let mut parts = version.split_whitespace().next().unwrap_or("").split('.');
    let mut number = || parts.next().and_then(|s| s.parse::<u32>().ok());
    matches!((number(), number(), number()), (Some(a), Some(b), Some(c)) if (a, b, c) >= (2, 1, 147))
}

impl Launcher {
    pub(super) fn launch_review(
        &self,
        ws: &Workspace,
        dir: &Path,
        project: &str,
        target: &Target,
    ) -> Result<i32> {
        let command = || {
            let mut cmd = self.command(ws, dir);
            crate::git::clear_git_environment(&mut cmd);
            cmd
        };
        let mut child = command();
        let interactive = prompt::interactive();
        if self.tool == Tool::Claude && !interactive {
            child.arg("--print");
        }
        match self.tool {
            Tool::Codex => {
                let (option, value) = match target {
                    Target::Live => ("--uncommitted", None),
                    Target::Commit { sha } => ("--commit", Some(sha)),
                    Target::Branch { base, .. } => ("--base", Some(&base.sha)),
                };
                let help = probe(command(), &["review", "--help"]);
                if help.split_whitespace().any(|word| word == option) {
                    child.args(["review", option]).args(value);
                    return self.launch(child);
                }
                if !interactive {
                    child.arg("exec");
                }
            }
            Tool::Claude if !matches!(target, Target::Live) => {
                if claude_local_review(&probe(command(), &["--version"])) {
                    let range = match target {
                        Target::Branch { base, head } => {
                            Some(format!("{}...{}", base.sha, head.sha))
                        }
                        Target::Commit { sha } => {
                            // Root commits have no parent to use in Claude's single-commit range.
                            let parents = git(dir, &["rev-list", "--parents", "-1", sha, "--"])?;
                            parents
                                .split_whitespace()
                                .nth(1)
                                .map(|p| format!("{p}..{sha}"))
                        }
                        Target::Live => unreachable!(),
                    };
                    if let Some(range) = range {
                        child.arg(format!("/code-review {range}"));
                        return self.launch(child);
                    }
                }
            }
            Tool::Claude => (),
            Tool::Agy => {
                child.arg(if interactive {
                    "--prompt-interactive"
                } else {
                    "--print"
                });
            }
            _ => bail!("{} does not support review", self.tool),
        }
        let instruction = match target {
            Target::Live => format!(
                "Review only the staged, unstaged and untracked changes in this {project} worktree."
            ),
            Target::Commit { sha } => {
                format!("Review the changes introduced by commit {sha} in {project}.")
            }
            Target::Branch { head, base } => format!(
                "Review the changes introduced by source branch {} ({}) relative to target branch {} ({}) in {project}. Use those fixed commits.",
                head.name, head.sha, base.name, base.sha
            ),
        };
        child.arg(instruction);
        self.launch(child)
    }
}
