### Added

- On Linux, `RECUR_TERMINAL_MEMORY_MAX` and `RECUR_TERMINAL_MEMORY_SWAP_MAX` on a machine that runs `recur-host` cap the memory of each terminal, so one runaway job cannot take the whole machine down. Off by default. See [Other machines](/concepts/machines).

### Changed

- Terminals on a machine that runs `recur-host` keep running when the host restarts or updates. Dev servers and watchers in them go on, and each terminal shows its recent output when the host is back.
