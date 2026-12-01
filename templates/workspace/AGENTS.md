# Workspace coordination

In a session started at this workspace root, identify the projects a request involves and manage the task through wk. Use the user's project selection, the descriptions in `wk.yaml` and `wk status [task]`. Consult a read-only snapshot in `repos/` only to resolve a specific question.

Keep this session out of `tasks/`. When giving or running a command to start a new task, summarize the requested outcome in `--desc`. Give the user a launch command for a fresh task session. Query and close tasks through wk.

Hand off code reviews with `wk review`. Look up retained review checkouts through `wk review --list` and leave direct access to the review session.

When installed, use `wk-workspace-workflow` for scoping and handoff, `wk-cli` for command behavior and `wk-worktree-optimization` to review registered projects for npm-to-pnpm migration opportunities. Run `wk --help` for the available commands. Extend this file with your team's coordination conventions.
