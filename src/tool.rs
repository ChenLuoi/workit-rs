use crate::{prompt, tasks::Phase, workspace::Workspace};
use anyhow::{Context, Result, ensure};
use clap::{
    ValueEnum,
    builder::{PossibleValuesParser, TypedValueParser},
};
use console::style;
use inquire::{MultiSelect, Select};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fmt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Codex,
    Claude,
    Agy,
    Vscode,
    Zed,
}

impl fmt::Display for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.to_possible_value().unwrap().get_name())
    }
}

impl Tool {
    const REVIEW_TOOLS: [Tool; 3] = [Self::Codex, Self::Claude, Self::Agy];

    pub fn review_parser() -> impl TypedValueParser<Value = Self> {
        PossibleValuesParser::new(
            Self::REVIEW_TOOLS
                .iter()
                .filter_map(Self::to_possible_value),
        )
        .map(|name| Self::from_str(&name, false).expect("validated review tool"))
    }

    fn commands(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["codex"],
            Self::Claude => &["claude"],
            Self::Agy => &["agy"],
            Self::Vscode => &["code"],
            Self::Zed if cfg!(target_os = "linux") => &["zed", "zeditor"],
            Self::Zed => &["zed"],
        }
    }

    pub fn executable(self) -> Option<PathBuf> {
        let path = env::var_os("PATH")?;
        for name in self.commands() {
            for dir in env::split_paths(&path) {
                #[cfg(windows)]
                let candidates =
                    ["exe", "cmd", "bat"].map(|ext| dir.join(name).with_extension(ext));
                #[cfg(not(windows))]
                let candidates = [dir.join(name)];
                for candidate in candidates {
                    if !candidate.is_file() {
                        continue;
                    }
                    #[cfg(unix)]
                    if rustix::fs::access(&candidate, rustix::fs::Access::EXEC_OK).is_err() {
                        continue;
                    }
                    return std::path::absolute(candidate).ok();
                }
            }
        }
        None
    }
}

pub fn available_tools(enabled: &BTreeSet<Tool>) -> Vec<Tool> {
    enabled
        .iter()
        .copied()
        .filter(|t| t.executable().is_some())
        .collect()
}

pub fn select_tools(saved: Option<&BTreeSet<Tool>>) -> Result<BTreeSet<Tool>> {
    ensure!(
        prompt::interactive(),
        "use wk setup --shared --tools <list> outside a terminal"
    );
    eprintln!(
        "Choose the tools to enable for this workspace. You can change them later with wk setup --shared."
    );
    pick_tools(Tool::value_variants(), saved)
}

pub(crate) fn pick_tools(tools: &[Tool], saved: Option<&BTreeSet<Tool>>) -> Result<BTreeSet<Tool>> {
    if tools.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut choices = Vec::new();
    let mut defaults = Vec::new();
    for (i, &tool) in tools.iter().enumerate() {
        let installed = tool.executable().is_some();
        let checked = match saved {
            Some(selection) => selection.contains(&tool),
            None => installed && matches!(tool, Tool::Codex | Tool::Claude | Tool::Agy),
        };
        if checked {
            defaults.push(i);
        }
        let label = if !installed {
            style(format!("{tool} (not installed)"))
                .for_stderr()
                .dim()
                .to_string()
        } else if tool == Tool::Vscode {
            format!("{tool} ({})", tool.commands()[0])
        } else {
            tool.to_string()
        };
        choices.push(label);
    }
    let selected = MultiSelect::new("Enable tools", choices)
        .with_default(&defaults)
        .with_help_message("↑/↓ move, Space toggles, Enter saves. An empty selection is allowed.")
        .raw_prompt()?;
    Ok(selected
        .into_iter()
        .map(|option| tools[option.index])
        .collect())
}

impl Workspace {
    pub fn run_tool(&self, task: Option<&str>, requested: Option<Tool>) -> Result<i32> {
        let index = self.active_index()?;
        ensure!(
            index
                .tasks
                .values()
                .any(|record| record.phase == Phase::Active),
            "no active tasks. Start a task with wk start <task> <project> [--desc \"Describe the requested outcome\"]."
        );
        let name = task.context(
            "specify an active task with wk run <task>. List active tasks with wk status.",
        )?;
        let record = index.into_task(name)?;
        let dir = self.active_path(name, &record, None)?;
        let launcher = self.choose_launcher(requested, false)?;
        let mut child = launcher.command(self, &dir);
        if matches!(launcher.tool, Tool::Vscode | Tool::Zed) {
            child.arg(".");
        }
        launcher.launch(child)
    }

    pub(crate) fn choose_launcher(
        &self,
        requested: Option<Tool>,
        review: bool,
    ) -> Result<Launcher> {
        let mut enabled = self.local_config()?.enabled_tools(&self.config()?);
        if review {
            enabled.retain(|tool| Tool::REVIEW_TOOLS.contains(tool));
        }
        let tool = match requested {
            Some(tool) => tool,
            None => {
                ensure!(!enabled.is_empty(), "no tools enabled; run wk setup");
                let available = available_tools(&enabled);
                ensure!(
                    !available.is_empty(),
                    "none of the enabled tools are on PATH; check their installation or run wk setup"
                );
                ensure!(
                    prompt::interactive(),
                    "specify --agent <tool> outside a terminal"
                );
                if review && available.len() == 1 {
                    available[0]
                } else {
                    Select::new("Launch tool", available).prompt()?
                }
            }
        };
        // Read again after the picker in case another terminal changed the settings.
        let enabled = if requested.is_none() {
            self.local_config()?.enabled_tools(&self.config()?)
        } else {
            enabled
        };
        ensure!(
            enabled.contains(&tool),
            "{tool} is not enabled in this workspace; run wk setup"
        );
        let exe = tool.executable().with_context(|| {
            format!(
                "{tool} is enabled but {} was not found on PATH",
                tool.commands().join(" or ")
            )
        })?;
        Ok(Launcher { tool, exe })
    }
}

pub(crate) struct Launcher {
    pub tool: Tool,
    pub exe: PathBuf,
}

impl Launcher {
    pub fn command(&self, ws: &Workspace, dir: &Path) -> Command {
        let mut child = Command::new(&self.exe);
        child.current_dir(dir);
        if env::var_os("WK_WORKSPACE").is_some() {
            child.env("WK_WORKSPACE", &ws.0);
        }
        child
    }

    pub fn launch(&self, mut child: Command) -> Result<i32> {
        let tool = self.tool;
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(child.exec()).with_context(|| format!("launch {tool}"))
        }
        #[cfg(not(unix))]
        Ok(child
            .status()
            .with_context(|| format!("launch {tool}"))?
            .code()
            .unwrap_or(1))
    }
}
