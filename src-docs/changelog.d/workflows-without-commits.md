### Fixed

- Review & fix, `/review`, `/re-review`, `/simplify-review` and `/open-pr` work in a repository with no commits yet, instead of failing with "ambiguous argument 'HEAD'".
- When a workflow fails or is stopped before an agent starts, that agent's card no longer stays on "working" or "planning".
