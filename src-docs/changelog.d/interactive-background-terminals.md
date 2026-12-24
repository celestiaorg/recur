### Changed

- Pressing Ctrl+C in an agent's background process counts as stopping it, like the Stop button: the agent no longer gets a turn about the exit.

### Fixed

- A terminal now says when its process has ended. Pressing Ctrl+C in an agent's background process stopped it but left only `^C` on screen, as if nothing had happened.
