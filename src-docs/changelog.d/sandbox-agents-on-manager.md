### Changed

- Every agent runs inside a sandbox as it does on your Mac: Claude Code, Codex, Cursor, OpenCode and Antigravity with their own tools, your project's own settings and their sessions in the sandbox, and your own model endpoints and ChatGPT account with Recur's tools. Your logins stay on the machine that manages the sandbox: the sandbox gets stand-in credentials, and only its model requests go through that machine, which signs them with your login.
- If the managing Mac sleeps or quits, its sandboxes' agents stop with a message that names it, and a turn can be retried when it is back. An always-on `recur-host` keeps them working.
- A sandbox that is made again from its backup picks its Claude Code and Codex conversations up where they were.

### Security

- No login, model key or model host is put into a sandbox or its default network rule. A sandbox reaches its models only through the managing machine, which forwards only the requests an agent needs and answers sign-in requests itself.
