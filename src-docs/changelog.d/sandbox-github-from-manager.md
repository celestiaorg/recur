### Changed

- Sandboxes no longer get a GitHub token. **Open PR** and **Push** for a sandbox workspace push its committed branch and open the pull request from this machine (or your Manager) with your own `gh` sign-in, and the pull request's checks and actions come from there too. Agents in a sandbox are told to commit and leave pushing to Recur.
- **Update with base** and **Pull** for a sandbox workspace fetch from GitHub on this machine (or your Manager) and bring the new commits into the sandbox, so they work for private repositories. A sandbox workspace whose pull request is merged on GitHub is marked merged.

### Removed

- The GitHub token in sandbox profiles. **Merge** without a pull request is not available for a sandbox workspace: open a pull request instead.
