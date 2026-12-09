### Changed

- Your own model endpoints and a ChatGPT account get the repo's `AGENTS.md`, `CLAUDE.md` and `CLAUDE.local.md` from Recur, wherever the workspace runs.
- Recur's Edit and Write refuse a file the agent has not read or that changed since it did, as Claude Code's own tools do.
- A failed command now shows its exit code first, and your shell profile's messages no longer appear in every command's output.
- Cursor always reads the repo's `.cursor/rules` and `AGENTS.md` and your `~/.cursor` settings.

### Removed

- **Ignore project Cursor config** in Settings → Providers.

### Fixed

- Claude Code chats now get each turn's mode, Simplify and context notes after the first turn. Before, a continued Claude session kept the notes it started with.
