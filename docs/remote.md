# Remote hosts

One Recur window drives workspaces on this machine and on other machines, and a phone can check on any of them. Each machine owns its own `recur.db`, worktrees, logins and agents. Every client (the in-process window, another desktop, a phone) is a viewport: closing one never stops work.

This is the v0 contract. Code that departs from it updates this file in the same commit.

Where workspaces run, the Manager, saves and moves are in `places.md`, which replaces this file where they differ.

## Pieces

| Piece | Where | What |
|---|---|---|
| Protocol, server, client, router | `crates/remote` (`recur-remote`), above `recur-services`, no GPUI | Frames, generated dispatch and proxies, device tokens, id prefixes |
| Headless host | `crates/host` (binary `recur-host`), launched by `recur host …` | Boots `AppServices` without a window and serves it |
| Desktop as a host | `recur-desktop` | "Allow remote control" serves the same listener from the running app |
| Manager | `recur-host` and `recur-desktop`, `src/server/relay.rs`, `src/router/managing.rs` | The router in the host: every machine it has, for the apps and phones that use it (`places.md`, Manager) |
| Desktop as a client | `recur-desktop`, views | The router stands in for `Services`: local in-process, remote over proxies |
| Phone | `crates/remote/web`, `src/server/phone.rs`, `src/push` | Static page, no build step, embedded in the host and published on Recur's website; its read models and limits; Web Push |
| Phone link | `crates/phone-link` (`recur-phone-link`), `src/server/p2p.rs`, `src/client/transport.rs` | The website's page and other desktops reach a host over iroh: the browser's end in wasm, the host's endpoint, a desktop's end |

Local calls never cross the network or serialization.

## Transport

One WebSocket carries calls, replies and events, so terminal input stays ordered. JSON text frames. The same listener answers `POST /pair`, `GET /health` (product, protocol version only), the phone page, and in a dev build `GET /dev/pair` (Phone page, below). Assets and dropped-file uploads travel as chunked frames on the socket (any reply over 256 KB does).

- Default listen address is loopback, port 7391. A tailnet address (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) may be given. Any other address is refused unless the operator passes an explicit flag that says traffic is not encrypted.
- Desktop clients reach a host by `ssh://[user@]host[:port]` (system `ssh -W` to the host's loopback port, so the user's ssh config and agent apply; `?port=N` names a host listening elsewhere), `ws://` to loopback or a tailnet address, `wss://` (for example `tailscale serve`), or `iroh://<NodeId>` (below).
- A host that listens also runs an iroh endpoint for phones that open the page on Recur's website (Phone page, below) and for desktops.

**Desktops over iroh.** `iroh://<NodeId>[?relay=URL[&token=T]]` dials the host's endpoint from a native one, which finds a direct path where the two networks allow it and keeps the relay where they do not. Each connection is one stream: `recur/ws` carries the frames of `/ws`, so prove, proof, hello, the 20 s tick, reconnects and sleep detection are those of `ws://`; `recur/runner` those of `GET /runner` (a runner that dials its Manager, `places.md`); `recur/pair` one pairing. The client's key is `iroh-client.key` in its data dir (0600), so its NodeId stays the same across restarts; a process binds one endpoint for each relay that its targets name. `remoteRelay off` on the host offers no NodeId, and Tailscale and ssh work as before.
- `Origin` is checked on browser upgrades. A token is required before any frame other than `prove` and `hello`, and until then at most 16 KB is read. An HTTP connection that does not become a WebSocket lasts at most a minute.

**Hello.** A desktop first has the host prove that it knows this device: `prove` (the hash of the token's hash, a nonce) is answered with `proof` (an HMAC of both sides' nonces under the token's hash, a nonce), and only then does it say `hello`, with the token under a one-connection pad made the same way. The host checks the token, not the hash, so a copy of `remote.json` does not let anyone in. Another user of the host can take the port while the host is down, and clients reconnect by themselves, so whatever answers learns nothing it can use later. A browser cannot check who serves its page and sends the token itself. Client sends protocol version, app version, device token, client id, and the last `{epoch, seq}` it saw. Host replies with its protocol and app version, permanent machine id (random, stored in the data dir), display name, device scope and epoch. A protocol mismatch is refused with which side to upgrade. `hello` may ask for `view: "all"` and a call may name a `place` and a `viewer` (`places.md`, Manager); the fields are optional and the protocol version is the same.

**Calls.** `{id, method, args}`. `id` is unique per client. The host runs each call detached from the connection and remembers a bounded number of recent results per device and client, so the same `id` after a reconnect returns the first result and never runs twice. A call whose outcome is unknown (host restarted, or its result was forgotten) fails with an explicit "may or may not have run" error and is never retried silently; `welcome` says whether the host still remembers the client. Memory of results is per host process. Calls that set the connection's own state (focus, watching, attach, detach, acknowledge) are not remembered: they run in order, again on every send. Terminal and LSP writes keep their order, and messages to one chat start in order, also when a reconnect or a stalled network delivers several at once (their calls last as long as their turns, so each waits only for the one before it to start). Dropping a call on the client does not cancel it on the host.

**Events.** Each event has a sequence number within the host's epoch (one per process, or per listener when a desktop turns remote control off and on). The host keeps a ring bounded by bytes. A reconnect inside the ring replays; outside it, or in a new epoch, the host sends `resync` and the client reloads its lists. A client's outbound queue is bounded; overflow closes that connection, and it resyncs. A client drops an event over 4 MB and takes it as missed, so that a Manager's clients are not closed by one machine's. `term.data` goes only to the clients attached to that terminal, after the attach reply, and is neither numbered nor replayed (attaching again repaints); LSP frames go only to the client that opened the session (the last to ask for it). Which events a device gets is a table too, default deny: the host's own window events (menus, updater, file drops, `recur <path>` opens) stay there. A phone gets `session.*` events only for the chat its connection shows (`set_workspace_chat_focus`), since snapshots of every running chat would stream to it otherwise; it loads the transcript after it focuses a chat, so a replay without them loses nothing. A `tick` every 20 seconds keeps the connection alive and carries the sequence number.

`session.delta` and `session.thinking` carry the whole block so far on the host. On the wire a connection gets a block whole once and then only what was added (`more`), and the ring keeps only the latest snapshot of each block, so a replay is whole too.

**Files.** Uploads are chunked with a length cap and land in the host's own storage; the client never names a host path to write to.

**A sandbox's agents.** Port streams (binary frames, `crates/remote/src/ports.rs`) also carry what a Manager reaches of a box (`places.md`, Sandboxes). `agents: model` is a stream that waits in the box for a connection of one of its agents to its model: the Manager keeps two open to each running box it manages and opens another as soon as one carries data; the box's host parks them (`server/model.rs`) and hands each to a connection that its loopback proxy (`HTTPS_PROXY` of the box, port 7392) takes for a model host. The Manager's end is its model proxy (`model_proxy.rs`), in process. The connection of the Manager that parked a stream last tells the box's engine whether its Manager is there (`BoxAgents::away`). A box's host answers them only on its own connection from the Manager (`recur-host --provision` sets `RemoteHost::sandbox_agents`); an `Open` with a `place` and `agents` is refused, so nothing connected through the Manager reaches them.

## Devices

`recur host pair` prints a one-time code (single use, 10 minutes, rate limited, all dropped after five wrong guesses) and a pairing link, with a QR code for a phone. The operator picks the kind on the host (`--kind desktop|phone`): a desktop code may also pair a phone, never the reverse. **Pairing links.** A link holds everything another device needs, in the fragment, which no server sees: `https://recur.build/pair/#pair=CODE&host=NODEID`, with `&relay=URL` for a host on its own relay and `&token=T` for that relay's login. A desktop's link is the phone's, so it works on either: a phone opens it, and a desktop pastes it into Add a machine or `recur host join`. There it becomes the target `iroh://NODEID[?relay=URL&token=T]` and the code (`recur_platform::pairing::parse_link`). Without a NodeId (`remoteRelay off`) a host with a reachable address gives `<address>/#pair=CODE` or `http://<tailnet address>/#CODE`, which becomes `wss://` or `ws://`; one on loopback gives a code only. A wrong or expired code says to make a new one on that machine; a phone's code pasted on a desktop says to use Pair a desktop.

Too many failed codes or tokens from one address in a minute lock it out; a paired device still gets in, since every client behind ssh or a local proxy shares an address. `POST /pair` exchanges it for a 256-bit device token; the host stores only its hash, with a name, kind and last-seen time. `recur host devices` and `recur host revoke` manage them; revoking closes live connections. Desktop tokens live in the OS credential store through the existing secret vault.

| Kind | May call |
|---|---|
| Desktop | Everything except a short deny list (window state, updater, `clear_all_data`, test hooks). Credentials can be written, never read back |
| Phone | What the phone page calls: `phone.*` (below), answers to permissions, questions and escalations, approve a plan, stop/pause/resume, branches, the model catalog, read and unread marks, focus |

A phone's lists and writes are `phone.*` methods (`src/server/phone.rs`, also default deny), not the services' own: a project carries its environment, a workspace list its worktree paths and a transcript every tool result, and `send_workspace_message` takes flags, attachments and a display text. The read models leave those out, page the transcript and render markdown. The writes take only what a phone may choose:

| Call | A phone chooses | The host fills in |
|---|---|---|
| `phone.send` | workspace, chat, text, images (`{id, name, mime, data}`, base64, checked as a desktop paste is); for this message on, a mode (`agent`, `ask`, `plan`, `review`, `loop`), a model of the host's catalog, and flags (`{dimension: value}`, e.g. effort, context, speed) with values the catalog offers for it; for Autopilot, a workflow and a policy the machine's Settings leave on | Otherwise the tab's own model, flags and mode. Flags not chosen stay what the tab has where the model has them, else the model's defaults; a flag the model lacks is dropped. A chosen workflow or policy is the chat's from then on (`remember_chat_loop_policy`), the other kept; without one the engine engages the chat's, the workspace's, or Settings' default. A mode is refused in a workflow's chat. A prompt action with a mode goes where the desktop sends it (`pick_prompt_tab`: an idle chat in its mode and group, else a new one; for an Autopilot action, not a chat that ran a workflow) in that chat's model; an Autopilot action engages its workflow with the goal its script prints, and the answer is `{code, note}`. When that chat is not the one typed in, the answer comes once the turn there begins (the send goes on without it), so the page follows it as the desktop switches tabs; a send that ends sooner answers whole. A chat opened for it that is still empty when the send ends is closed, as the desktop opens none for an action that sends nothing |
| `phone.create` | project, machine, base branch, mode, model, flags, first message and its images | The model's default flags for those not chosen. The host sends the first message when the worktree is ready, so the phone may lock |
| `phone.move` | workspace, machine, whether it stops what runs; that it recovers, which must be what the host finds too | Why a place is refused, the save that goes on (`places.md`, Ownership and moving) |
| `answer_permission` | allow or deny, reason | `remember` is refused: the phone showed one call |
| `answer_question` | choice, text, images | |

What it reads, and why that is little:

| Call | Gives | Leaves out |
|---|---|---|
| `phone.models` | What a machine offers and its mode defaults; the workflows and policies its Settings leave on, and its default of each | Settings |
| `phone.commands` | The composer's `/` menu: the prompt actions Settings leaves on, each marked when it starts a workflow, and the skills a person may invoke with their scope | Scripts, paths |
| `phone.complete` | At most 25 suggestions of an action's complete script for the args typed after it, as the first arg; a TypeScript one runs on the host without language server problems | Hits that open settings, as a line that does nothing |
| `phone.moves`, `phone.move_places` | The moves under way; where a workspace may go, the titles of programs that would end, the names of files a save lacks | Files a move offers to copy |
| `phone.home`, `phone.inbox`, `phone.prs` | The sidebar, the Inbox and the PR list as rows; mode defaults; whether follow-ups queue; sandboxes' states and the names of profiles | Environments, commands, paths, transcripts, settings |
| `phone.workspace` | Branch, base, state, chats, plan, PR, at most 50 open findings, at most 50 artifacts (`{id, title, kind}`) | The worktree's path |
| `phone.artifact` | One artifact by id, from that workspace's `artifacts/` only and by a plain file name, of any size: PNG, JPEG and SVG as a `data:` URL, Markdown as sanitized HTML, anything else as text | The stored path |
| `phone.chat`, `phone.step`, `phone.image` | 200 rows a page, each tool call as a worded line (`phone/steps.rs`, as `crates/panes/chat/src/tools.rs` words it); one call's detail, cut at 64 KB; a user message's image by file name, from that workspace's attachments only, as a `data:` URL; the chat's running background processes (id, title), when its last user message was sent, and its pending wakeup (due time, reason) | Tool bodies in the page; the worktree's path in file names |
| `phone.terminal` | The last 64 KB of plain output of a background process an agent started in the workspace, by id, with whether and how it exited | The user's own terminals; any process once it is gone. The output is not scrubbed of paths |
| `phone.changes` | At most 1,000 changed files of a workspace, a turn (`message_id`) or a PR (`pr_id`), with counts | Lines |
| `phone.sandbox` | Wakes one, has it sleep, tries again or gives up (`phone.create` starts one) | Keeping it awake, profiles, limits (removing its workspace deletes it) |
| `phone.diff` | One of those files, 400 lines a page and 20,000 in all, lines cut at 2,000 bytes | Any path the same source does not list as changed: `path` selects from the list and opens nothing |

Ask Recur is `phone.workspace`, `phone.chat`, `phone.step`, `phone.send` and `phone.image` with an empty workspace id: its tabs and whether each runs (`WorkspaceChatTab::running`, which only `list_app_chats` sets), a tab's transcript (turns without ids, so no fork, reset or changes), and a send in a model and effort of this machine's catalog, else the ones the tab last had (`app_chat_selection`); the mode is always Ask and there is no Simplify. The title bar starts chats with `new_app_chat`. When multiple chats are open, tapping the title opens a sheet for switching chats or closing one with `close_app_chat`. Focus is `set_app_chat_focus`, which streams that tab's `session.*` events as a chat of no workspace. A message sent while a turn runs queues rather than replacing it.

On a pull request a phone may comment in the conversation, approve, mark a draft ready and merge; the merge method is the project's, and line notes and other review kinds are refused (`phone::check`). An approval sends the line notes left pending on the desktop, and the confirm counts them. The page offers the merge by the desktop's rule (`pr_merge_action`), without Fix checks, Resolve conflicts and Update with base, which are asked for in the workspace's chat. It may also open another chat in a workspace, retry a workflow, and remove a workspace after reading its discard risk; removing a sandbox's workspace deletes its box.

Permission mode is a machine setting and phones cannot reach settings, so a phone cannot turn on bypass. It can ask an agent to do anything and approve that agent's calls; text it sends expands prompt actions (`/name`, and `/name args` for one that takes args) and skills as typing them on the desktop does. `phone.markdown` results are not remembered: it is pure and runs many times a minute while text streams. Nor are `phone.image` and `phone.artifact` results, which would crowd out those that must be.

A desktop token can open a terminal, so it is worth as much as ssh access. Enforcement is on the host, by method table (`crates/remote/methods.txt`), default deny. "Never read back" means a settings read carries a marker (`recur_remote::REDACTED`) where a credential is set; a write that still has the marker keeps the stored value, an empty one clears it.

Paired devices, the machine id and the iroh endpoint's secret key are in `<data dir>/remote.json` (0600). `recur-host --provision FILE` takes both from a file and deletes it: a sandbox's Manager makes them (`places.md`). `recur-host` keeps secrets in `secrets.json` beside `recur.db` and never reads the OS credential store, which may be missing or locked; keys saved in the store by the desktop app on the same data dir are entered again.

## Phone page

`GET /` is the page, revalidated each time with the service worker and manifest. Everything else is under `/a/<hash of all files>/` and immutable. The listener protects the page with Content-Security-Policy (`'self'` only, no inline script or style, no framing by other pages, trusted types), `nosniff`, `no-referrer` and the cross-origin policies. The files name each other by relative paths, so the website serves them under `/pair/`. GitHub Pages sets no headers, so the website's copy has the policy in a meta tag, with `'wasm-unsafe-eval'` and `connect-src https: wss:` for the relays (a self-hosted one can be anywhere), and `data-site` on `<html>`.

For an HTML artifact the phone passes the text to `artifact.html` in a sandboxed frame. Only this preview allows inline scripts and styles. It has an opaque origin, no access to the phone page or its storage, and a separate policy that blocks network resources.

The page comes from one of two places, with the same files:

- **Recur's website**, `https://recur.build/pair/` (`mise run site:phone`, published by `.github/workflows/pages.yml`). `recur host pair --kind phone` without `--url` prints `https://recur.build/pair/#pair=CODE&host=NODEID`, and `&relay=URL` with a self-hosted relay. `RECUR_PHONE_PAGE=https://…` (or `http://localhost:…`) in the environment of the app or `recur` points the link at another copy of the page, to try one the website does not have yet (on macOS the build needs `brew install llvm`). The page dials the host's NodeId with iroh compiled to wasm (`recur-phone-link`): one stream for each pairing (`recur/pair`: the `POST /pair` body in, its answer out) and one for each connection (`recur/ws`: the same WebSocket frames as `/ws`, handed to the same connection code, so hello, scopes, revocation and Web Push are those of `/ws`). iroh authenticates and encrypts to the NodeId the link pinned; nothing of Recur's own crypto is involved. Browsers cannot send UDP, so a browser always goes through a relay, which sees encrypted traffic and the two NodeIds. Every iroh client counts as one address in the failure throttle, since a browser makes up its NodeId.
- **The host**, `GET /` on its listener, as `tailscale serve` or a tailnet address reaches it. `recur host pair --kind phone --url <address>` prints `<address>/#pair=CODE`. The host does not know its name behind a proxy, so `--url` gives it. A debug build with `RECUR_PHONE_WEB=<dir>` (`mise run dev:phone`) reads the page's own files from that directory on every request, under a version taken from their modification times, so an edit to `crates/remote/web` shows on reload. `RECUR_REMOTE_LISTEN=<address>` serves that address with no relay whatever the settings say, so a dev app on a copy of the data dir runs beside the one that holds 7391 and its NodeId. With `RECUR_PHONE_WEB` set, the listener also answers `GET /dev/pair` with a new phone pairing code, only to a loopback peer whose `Host` is loopback (so a DNS-rebound site cannot ask), and 404 otherwise. The page served at `http://127.0.0.1:<port>` with no token asks for one and pairs itself.

`remoteRelay` (setting, for the app and `recur-host`; `recur-host --relay` overrides it) picks the relay: empty is n0's public relays, with n0's lookup of a NodeId's relay; an `iroh-relay` address is used alone and named in the link; `off` runs no endpoint. `remoteRelayToken` is the login of such an address, for a paid relay from iroh.computer or an `iroh-relay` with access control: a secret (the host's `secrets.json`, the app's credential store, `REDACTED` over the wire), used only with an address, and set on the host's relay with `RelayConfig::with_auth_token`. It goes in the link, which every device keeps with that host's pairing: the page in its per-host storage, a desktop in the target in `machines.json`, which is written 0600; the target a machine shows leaves it out. iroh sends it as a bearer header natively and as `?token=` from a browser. Devices paired before the relay or its login changed hold the old ones, so they pair again. n0's relays say they are for development and hobby use and rate-limit, and n0 supports only recent iroh versions on them. Their names end in a dot, for which WebKit refuses the certificate, so both ends use them without it (`recur_phone_link::n0_relays`). The key is made on the first start and kept, so the NodeId, and a page's pairing, survive restarts; a sandbox's host runs no endpoint.

A fragment is not sent to any server; the page takes the code out of the address before anything else and exchanges it once. The device token is in the page origin's `localStorage` and goes only into `hello`. The service worker never has it: a push says what to show and which screen to open, and the worker caches only the page's own files.

The page draws the desktop's icons, which the host joins into `icons.svg` from `crates/ui/assets/icons`, and its palettes, `themes.css`, which a test in `crates/ui/src/theme.rs` writes and compares (with text tones that read at 4.5:1). `nav.js` keeps one stack for the header's back, the browser's and the phone's: each screen and each open sheet is a history entry. The last known lists paint before the host answers: `localStorage` has the names, branches, states and counts of `phone.home`, `phone.inbox` and `phone.prs`, without the line that says what an agent does or asks, and nothing of a transcript or a request. Drafts and queued messages are there too. Forgetting the host, pairing again and being revoked clear it.

On the website, one origin holds several hosts: the page shows one at a time and keeps the tokens of the others (`recur.others`), and a pairing link to another host pairs it beside them. It keeps the drafts and queued messages of each host with it, drops the kept lists of the one it leaves, and loads again. A push subscription has one host's key, so notifications follow the host they were last turned on for. An iPhone's installed app starts without the link's fragment, so it scans the host's QR code with the camera (`read_qr` in `recur-phone-link`'s wasm decodes the frame); the link Safari copies, pasted into the code field, also pairs.

The website's page and its host can be of different versions. A protocol mismatch is refused as above; the page words it for its side ("this page is older than the host", reload) or names the host to update, and a method the host does not know is "update Recur on <host>". The ALPNs carry no version, so the hello always arrives.

Agent output is hostile. The host renders markdown with comrak and ammonia (raw HTML shows as its source, links are absolute http(s) or mailto with `rel`, images only from `data:`), within a time limit; the page puts that HTML in through one trusted-types policy and everything else through text nodes. Invisible and reordering characters are spelled out in requests, diffs, file names and branches. A permission request shows every argument in full, Allow stays off until the end of the input was on screen, and it takes a second tap elsewhere, with Cancel where the first one landed.

While offline a chat message is queued on the page (`recur.queued`), shown as waiting to send until it goes or is taken back; nothing else is sent. A chat's queue goes in order once the host is back and the chat does not run, one message after the turn of the one before. The first try gives a message its call id and client, kept with it until the host answers, so every try asks for the same call. A tab keeps its client id in `sessionStorage` over a reload, and call ids start at the time in microseconds, so they keep growing for that client. The id is taken out while the page runs and put back on `pagehide`, so a duplicated tab gets its own: two connections of one client close each other. A message tried before a reload is asked for again only when its client is this tab's and `welcome` says the host remembers it; otherwise it fails as "may or may not have run" and is not sent again.

## Web Push

The host posts to the browser's push service itself: RFC 8291 encryption and RFC 8292 VAPID on `aws-lc-rs`, no Recur server. `push.json` (0600) in the data dir has the VAPID key and one subscription per device, dropped on revoke, 404 or 410. Pushes: a permission request, a question, an escalation, and a chat that finished unseen (`attention.updated`), not for a chat some client is looking at (`ClientHooks::looking_at`) or that was settled within the 2 second burst window. A burst is one push. The payload is a title, a generic body with the host's name, and `inbox` or `<workspace id>/<chat code>`.

A phone names the endpoint, so the host treats it as hostile: https on port 443, no credentials, no redirects, no proxy, and every address the name resolves to must be public, checked when it subscribes and by the resolver that each connection uses. Response bodies are not read.

Push needs a secure context, and on iOS the installed page (whose storage is not Safari's, so it pairs itself). The page says which is missing.

## Host processes

`recur-host` and the desktop app each own the data dir (one or the other, by its flock) and serve the same listener through `recur_remote::RemoteHost`. `recur-host` always listens (`--listen`, `--allow-unencrypted`); the app follows the `remoteControl` and `remoteListen` settings, off by default. A launch beside `recur-host` is not handed off: its `Status` says `headless`, and the app shows a window that can send `Stop` and then start (`crates/desktop/src/host_running.rs`). `recur .` starts the app for that, or lets the host open the path where there is no app. `recur host` runs it, `host install` writes a systemd unit that kills the whole cgroup on stop, or a launchd agent, and `host pair`, `status`, `devices`, `revoke` and `stop` ask whichever process owns the data dir over its local socket (`pair` and `status` as JSON too, for who installs a host over ssh; `stop --if-idle` not while an agent works).

**Terminals across restarts.** `recur-host` spawns its terminals through a PTY owner (`recur_term::owner`): the same binary started as `recur-host --pty-owner <data dir>`, in a session of its own, and on Linux in a systemd user scope of its own (`systemd-run --user --scope`) so that stopping the service's cgroup does not end it. Without a user manager it stays in the service and ends with it, which the host logs. The owner holds only the PTY masters, their children and a 1 MB ring of raw output per PTY. It listens on `pty-v<N>.sock` in the data dir (0600, the peer's uid checked, and the token in `pty-v<N>.token`); one connection is one PTY. The host gets a copy of the master fd (SCM_RIGHTS) to write, resize and read the foreground group with, and the output as frames; only the owner reads the PTY. When the host stops it lets go of its terminals instead of ending them. When it starts it takes over the owner's terminals with their ids, title, cwd and ring, before restoring saved tabs, so a restored tab is one whose terminal is gone (the machine restarted, or the owner spoke another protocol). `N` is the protocol: a host never talks to an owner of another one, and starts its own beside it. The older owner is left alone, and its terminals are as ended to the new host. The owner exits when it has no live PTY and no host for 10 seconds, and hangs up its PTYs when its socket file is deleted with the data dir. The desktop app keeps its terminals in its own process, and they end when it quits.

**Memory cap per terminal** (`recur_term::memory`). With `RECUR_TERMINAL_MEMORY_MAX` or `RECUR_TERMINAL_MEMORY_SWAP_MAX` set on the host (`16G`, at least `256M`; swap may be `0`), the owner starts each new terminal as `systemd-run --user --scope -p MemoryMax=… -p MemorySwapMax=…`, so the kernel ends a runaway job inside that scope. The host reads them when it starts and passes them with each spawn; an invalid value turns the cap off and is logged. Without `systemd-run`, a user manager (`$XDG_RUNTIME_DIR/systemd/private`) or cgroup v2 the terminal starts without it, and the host logs why once. Nothing changes on macOS.

## Clients and focus

App focus, the focused chat, occlusion, the watched workspace and terminal attachment are per client. A chat counts as seen only while some connected client is really looking at it. The in-process window is a client. A host with no clients is unfocused. A dropped connection clears that client's focus, watch and attachments. Each terminal viewer acknowledges separately; a viewer that stops acknowledging for 5 seconds while it blocks the shell is detached (`term.detached`) and may attach again for the replay.

`AppServices::clients()` is the per-client handle. `connect()` mints a `ClientId` per connection, never reused, so a detached call that outlives its connection finds nothing to act on. `term.data` and `term.detached` events carry the one viewer they are for (`ClientId::viewer()`); the longest-attached viewer's emulator answers terminal queries, and the others' `term.data` payloads say `silent`.

## Generated code

`crates/remote/build.rs` parses the service traits in `crates/services/src/api` and generates the server dispatch, the client proxies and the router, so signatures are written once. Every method has a route and a device scope: methods with an id argument route by it; every other method needs a route in `methods.txt` (`local`, `by:<ids inside struct arguments>`, `here` for what opens something on the machine it runs on, `custom` for merged lists and focus), and a missing entry fails the build. `build/table.rs` is the parsed method table a generator works from; `recur_remote::METHODS` is the same at run time.

## Ids

Host ids never change and prefixed ids are never stored on a host. The remote proxy adds `<machine>~` to machine-scoped ids in results and events and strips it from arguments, where an id of another machine is an error. Permanent workspace ids stay bare, and projects and pull requests that are joined go by another machine's id (`places.md`, Identity). `<machine>` is `m` and the first 12 hex digits of the host's permanent id, so a rename or a new address keeps it. The separator is `~` and not `:`, which parts route targets (`chat:<id>:<code>`); `~` is in no generated id and needs no escaping in a URL. An id with no prefix is local. This covers project, workspace, PR, project group, terminal, LSP session, permission, question, escalation, inbox, schedule and app chat ids, map keys (`byWorkspace`, `byProject`), notification targets and asset URLs.

Where the ids are is derived from the types when the crate builds (`build/ids.rs`), as JSON rules per type. `ids.txt` says which fields are ids, of what, and which prose (messages, prompts) may name them; a field that looks like an id and is not listed there, or a type the build cannot find, fails the build. Ids that mean something only inside a workspace (chat codes, message, step and finding ids) stay as they are. `@workspace`, `@project` and `@terminal` mentions are written with the chat's machine's own ids, and only offer what that machine has. An asset URL without an id carries `machine=<machine>`.

A test drives every method and event through a proxy over a host whose strings name their own type and field, and fails if an id comes back without its prefix or a prefix reaches the host; once more with permanent ids, which must come back as they are. A save's manifest is opaque but for its workspace id, which has a test of its own.

## Routing

1. The ids among the arguments (or inside a struct argument) pick the machine: `places.md`, Calls.
2. Lists and totals merge: projects, groups, workspaces, PRs, inbox, briefing, attention counts, pending permissions and questions, terminal dock chrome, insights, app chats.
3. Calls with a machine choice and no id (add project, branches for a path, model list, loops, policies, roles, prompt actions, provider status and keys) take the machine from the view: `services.on(id)` is the services of the machine `id` is on.
4. The rest is local.

Ids of two machines in one call are refused, except that an order across machines (`reorder_*`) is this client's, and the local part of it this machine's. `Router` (`crates/remote/src/router`) is the desktop's `Services`; local calls pass straight through it.

A slow or unreachable machine never delays local results: a merged list is the local rows plus each machine's last known ones. The router keeps those current from the machine's events, and reloads them on every connection and resync, when it also tells the machine again what the window looks at and publishes `term.detached` so open panes attach again. `inbox.updated` and `briefing.updated` from a machine are passed on once its list is here; totals in `attention.updated` and `resource.updated` are replaced by the merged ones. `machines.changed` says that a machine's state or lists changed. Insights sums what adds up; typical waits and percentiles stay the busier machine's.

A disconnected machine keeps its last rows, marked offline and read-only, and an empty answer is never inferred from a lost connection. They are in `<client data dir>/machines/<machine>.json`, so a start without the machine shows them too. Waiting permission requests and questions are not kept. An unreachable machine does not count in the dock badge, which nothing here could clear.

Saved machines are in `<client data dir>/machines.json` (0600), their tokens in the vault under an item of their own (the settings' secrets are rewritten whole by whoever saves settings). A machine whose address answers with another machine id is refused, as is adding this machine, and as is adding a saved machine's id from another address: nothing proves an id when pairing. A saved machine becomes the Manager on the token it has, without a code (`places.md`, Manager).

## Desktop UI

Settings > Machines is in `recur-view-settings` (`sections/machines.rs`). This machine's half asks `Services::this_machine` (`ThisMachine`: status, pair, revoke), which the desktop fills with its `RemoteHost`; it is the same code `recur host` reaches over the local socket, in process. It is not a service trait, so it is never on the wire and a machine's own `Services` has none: a paired desktop cannot mint codes or revoke devices through the socket. (It could from a terminal, which is what pairing a desktop grants.) A machine's page is `SettingsView` again over that machine's services, so its provider groups are the local ones. `RemoteHost` follows `settings.updated`, which every save now publishes.

What a machine offers pickers (settings without credentials, models, workflows, policies, prompt actions: `Known`) is one of the lists the router keeps, on disk with the others. `AppState` reads it (`settings_on(id)`, `peek_model_catalog_on(id)`, `load_loops(id)`), so opening a picker never waits; it is asked for again on every connection, `settings.updated`, `bundles.changed`, and when a picker opens. `Services::on(id)` is an error for a machine without a connection, never this machine's services.

- Sidebar: one list (`places.md`, Views).
- Inbox, PRs and badges are merged; remote rows name their machine. Rows of a machine out of reach are in a collapsed Offline group and in no count.
- New workspace: "Runs on" picks the machine, and models come from it.
- Settings gains Machines: add, rename, forget, and per-machine provider status and keys. Add a machine starts at "It already runs Recur": one field for the pairing link that Pair a desktop shows there, with "Connect by address instead" (address plus code, which takes a link too) for Tailscale or ssh; "Install it over ssh" is the other way. "This machine" is one story: Allow remote control, Pair a desktop or a phone, the relay (n0's, one's own or paid with its token, or off), and the Tailscale address. Pair a desktop shows one link to copy; without a NodeId it shows the code and the address to type. A browser callback reaches this machine, so ChatGPT signs in there by device code and Codex, Claude and GitHub say what to run on the machine.
- Links to `localhost` and the list of ports: `places.md`, Ports. Versions and adding a machine over ssh: `places.md`, Runners over ssh.
- Actions that open something run on the client: sign-in links, Linear, `Open In` through ssh remotes where the editor supports it (`open_ssh_in`, which no device may call; the ssh name is the address's, or one the user gave). Reveal is hidden for remote files. No view reads a remote path from the local disk; a video is copied to a temporary file of at most 100 MB first.
- Project add on a remote machine uses a host folder picker (`list_directories`) or a clone URL (`clone_repository`). `add_project` with an id that is only a prefix (`<machine>~`) names the machine and no project.
- Out of reach: workspaces, PRs and Ask Recur chats show why in a strip, the composer, cards, editor saves and PR actions are refused before any call (`AppState::refuse_offline`), queued follow-ups are not flushed, and a failed send puts its text back into the composer, with the "may or may not have run" wording when that is what happened.
- The Terminals page is this machine's only.

## Approvals

A permission request waits for a human with no automatic deny by default, bounded only by what the agent CLI tolerates; where a CLI cannot wait, the turn parks and resumes on the answer, as `ask_user` does. A setting (`permissionTimeoutMinutes`) restores a timeout. A waiting request stops its turn's time limits. A request leaves every client's list on `permission.resolved`, whoever answered it and also when its agent stops waiting; a later answer errors. A parked question, and an answer its agent has not heard, survive a restart (`parked_question`); a permission request does not, and its inbox row is removed then.

What a CLI does with a blocked call, measured against mock model endpoints (2026-11-23). With the raised limits every measured CLI still took the answer after the longest hold tried: 90 minutes for Claude and Codex, 75 for OpenCode tools, 43 for an OpenCode approval. "None found" means within those holds:

| CLI | Blocked call | Unraised limit | What Recur does |
|---|---|---|---|
| Claude Code 2.1.322 | Permission prompt tool, Recur MCP tools | 60 s without response headers, then 5 min without progress; 27.8 h hard | Per-server `timeout` (24.8 days) plus event-stream keepalives from the MCP server |
| Codex 0.170.0 | App-server approvals | None found | Nothing to raise |
| Codex 0.170.0 | Recur MCP tools | 5 min, progress ignored | `tool_timeout_sec` (24.8 days) |
| OpenCode 1.18.21 | ACP `session/request_permission` | None found | Nothing to raise |
| OpenCode 1.18.21 | Recur MCP tools | 60 s without progress; 5 min without response headers | Event-stream progress keepalives |
| Cursor SDK 1.3.1 | Recur MCP tools (it has no native prompts) | 60 s (MCP SDK default, read from the bundle, not measured) | Parks after 45 s |
| Antigravity 1.6.0 | Recur MCP tools, ACP prompts | Unknown (needs a Google sign-in) | MCP tools park after 45 s; prompts wait |
| Recur's own harness | In process | None | Nothing to raise |

Parking (`ProviderCaps::mcp_call_hold`) withdraws the request, asks it again as a parked question and ends the turn. The answer resumes the chat naming the exact call and input; approving lets that exact call through once. Only chat turns park: a workflow agent on Cursor or Antigravity waits as long as its CLI does.

## Measured

2026-11-23, release build, an M-series Mac with about 3 of 16 cores busy with other work, host and client on one machine through a proxy that adds the delay. `cargo nextest run --release -p recur-host --run-ignored only --no-capture -E 'test(numbers::)'` prints them again. Median and spread:

| What | Loopback | 40 ms round trip | 150 ms |
|---|---|---|---|
| Local call through the router, against direct | 0.63 against 0.58 µs (p95 0.67 both) | | |
| Remote call | 70 µs (45 to 184) | 45 ms (42 to 46) | 154 ms (152 to 157) |
| Keystroke echo in a terminal (8 ms of it is output coalescing) | 10 ms (8 to 12) | 50 ms (44 to 57) | 159 ms (154 to 167) |
| Connected again after a reset, backoff included | 0.36 s | 0.47 s | 0.79 s |
| 1 MB paste | 95 ms | 129 ms | 236 ms |
| `yes` for 10 s, on the wire | 354 MB | 7.6 MB | 3.3 MB |
| Ctrl-C during it | 26 ms | 69 ms | 183 ms |
| Transcript of 2,000 messages (3,000 rows, 0.9 MB; 139 ms of it is the host's work) | 139 ms | 179 ms | 286 ms |
| Everything a workspace view asks first, with that transcript | 140 ms | 180 ms | 290 ms |

- The terminal's acknowledgement window is what bounds `yes` at a distance, and memory with it: host 48 to 64 MB, client 22 to 43 MB, whatever the link.
- Router start with a machine that accepts and never answers: 30 µs (19 to 123), and the first local list 2.5 µs against 1.8 µs without the router. Nothing waits for it.
- Opening a workspace on a machine the first time is three rounds of calls (21, 8, 1). The first holds the chat, the tree and git state; the second the diff; the model catalog is the router's copy and no call. Opening it again is one round of 4 or 5.
- A reply of 87 KB in 10,000 deltas is 1.9 MB on the wire (436 MB when each delta carried the block). A 200 KB/s client follows 100 deltas a second for a minute without being dropped.
- Memory: a host 43 MB idle and 52 MB after 10,000 events; a client process 16 MB and 150 MB, then level.

Through a Manager (`what_a_manager_costs`, 2026-11-24, the same Mac, every process on it):

| What | Direct | Through a Manager |
|---|---|---|
| Remote call | 76 µs (p95 102) | 94 µs (p95 314) |
| Keystroke echo in a terminal | 8.3 ms (p95 11.8) | 6.8 ms (p95 11.7): the coalescing decides |

A reply of 6,000 deltas in 22 s (280 a second) costs the machine 1.3 s of CPU. The Manager spends 0.69 s on it when nobody is there (its router follows every machine), 0.93 s with an app, 1.27 s with an app and a phone that shows the chat. A sleeping machine is noticed after 60 s and back 0.6 s after it woke; a save is there 2.7 s after a turn (2 s of it waits for a burst to end).

`crates/host/tests/e2e` drives a real host through the router with a scripted model; `RECUR_E2E_CLIS=1` (macOS) runs it on the installed Claude Code and Codex too, in a sandbox without logins or network.

What a person waits for: a client notices a network that goes silent after 60 seconds (a reset or a closed socket at once), keeps showing its last rows meanwhile, and what was asked in that time is answered after the reconnect or fails with "may or may not have run". A turn never waits for a client. A host killed in mid-turn resumes its chats when it starts, as the desktop does; the message that started the turn answers "may or may not have run" on the client even though it ran. What Claude Code was running ends when the host starts again, and Codex ends with the host; a command Recur's own harness was running goes on (systemd's cgroup ends it, launchd does not).

`ssh://` needs the host's key in `known_hosts`: with nobody to ask, ssh's own "Host key verification failed." is shown for an unknown key as for a changed one. `ssh <host>` in a terminal accepts it.

## Out of scope for v0

Cloud provisioning, relays that Recur runs, bots, native phone apps, and teams.
