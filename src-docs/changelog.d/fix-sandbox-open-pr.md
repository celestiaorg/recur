### Fixed

- Sandboxes whose network allows GitHub can do everything with GitHub that a machine can: Open PR opens a GitHub pull request when the project opts in, and Push, Merge, Fix checks, Address review and an agent's own `gh` and `git push` work. Recur signs those requests with your `gh` login from outside the sandbox, so no GitHub token is stored in it. Repositories cloned over SSH work too.
- Commits in a sandbox no longer fail for lack of a name and email: they use the ones git has on the machine that runs the sandbox, and are signed with your GPG or SSH key when you sign commits there. The key never goes into the sandbox.
- Sandbox images include `python3`, so Review, Fix checks and the other Chat prompts run in a sandbox.
