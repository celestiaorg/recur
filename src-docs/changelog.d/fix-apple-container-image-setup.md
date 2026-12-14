### Added

- Recur's sandbox image includes `mise`, so a project's setup command can run `mise trust` and `mise install` there.

### Changed

- Agents in a sandbox find programs the setup command installs in `~/.local/bin` or with mise.
- When a project's setup command fails in a sandbox, the error says the sandbox starts without your project's tools.

### Fixed

- A sandbox workspace whose setup command fails now shows the error instead of spinning on "Setting up the worktree…" after its sandbox goes to sleep.
