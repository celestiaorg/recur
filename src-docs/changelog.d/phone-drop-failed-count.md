### Changed

- Phone chat transcripts match the desktop. A folded run of tool calls no longer adds a failed count, and its summary counts compactions and model fallbacks. Compactions, model fallbacks and subagent notices fold into the run of steps.

### Fixed

- The phone shows agent errors as error cards and stopped turns as a "Stopped by user" row, instead of plain replies.
- The phone no longer shows engine messages as your messages: retries and "continuing" notes are hidden, and answers to the agent's questions show as the answer instead of the full prompt.
- The phone no longer shows a separate row for launching a subagent.
