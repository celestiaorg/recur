<script lang="ts">
  import AppDemo from "./lib/components/AppDemo.svelte";
  import LoopFlow from "./lib/components/LoopFlow.svelte";
  import MachineRoutes from "./lib/components/MachineRoutes.svelte";
  import ProviderIcon from "./lib/components/ProviderIcon.svelte";
  import {
    docs,
    downloadLabel,
    downloads,
    github,
    linuxBuilds,
    linuxFormats,
    loopExample,
    telegram,
    visitor,
    wordmark,
    x,
  } from "./lib/site.svelte";

  const agents = [
    ["claude", "Claude Code"],
    ["cursor", "Cursor"],
    ["codex", "Codex"],
    ["antigravity", "Antigravity"],
    ["opencode", "OpenCode"],
  ];

  const briefs = [
    {
      label: "Needs you",
      image: "default",
      detail: "Answer open questions, flag unfinished work, and send your feedback to the agent in one reply.",
    },
    {
      label: "Proof",
      image: "proof-running",
      detail: "Did the tests run on the latest code? Inspect the output, spot stale results, and rerun checks in place.",
    },
    {
      label: "Structure",
      image: "structure",
      detail: "Trace changes across files with diagrams of APIs, dependencies, schemas, and tools. Jump from a diagram to the code.",
    },
    {
      label: "Risk",
      image: "risk-note",
      detail: "See what could break and why. Ask the reviewer to investigate a specific risk before you sign off.",
    },
  ];
  let selected = $state.raw(briefs[0]);
</script>

{#snippet arrow()}
  <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" aria-hidden="true">
    <path d="M8 2v12m-5-5 5 5 5-5" />
  </svg>
{/snippet}

{#snippet cta(id: string)}
  <div class="bn-actions">
    <div class="split">
      <a class="bn-button" href={visitor.download}>
        <svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M12 3v12m-5-5 5 5 5-5M4 15v5h16v-5" />
        </svg>
        {downloadLabel}
      </a>
      <button type="button" aria-label="Other downloads" popovertarget={id} style:anchor-name="--{id}">
        <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true">
          <path d="m3.5 6 4.5 4.5L12.5 6" />
        </svg>
      </button>
    </div>
    <a class="bn-button github" href={github} aria-label="View on GitHub">
      <svg aria-hidden="true" width="22" height="22" viewBox="0 0 24 24" fill="currentColor" stroke="none"><path d="M12 2a10 10 0 0 0-3.2 19.5c.5.1.7-.2.7-.5v-1.7c-2.8.6-3.4-1.3-3.4-1.3-.5-1.1-1.1-1.4-1.1-1.4-.9-.6.1-.6.1-.6 1 .1 1.5 1 1.5 1 .9 1.5 2.3 1.1 2.9.8.1-.6.3-1.1.6-1.3-2.2-.3-4.6-1.1-4.6-4.9 0-1.1.4-2 1-2.7-.1-.3-.4-1.3.1-2.7 0 0 .8-.3 2.7 1a9.4 9.4 0 0 1 5 0c1.9-1.3 2.7-1 2.7-1 .5 1.4.2 2.4.1 2.7.6.7 1 1.6 1 2.7 0 3.8-2.3 4.6-4.6 4.9.4.3.7.9.7 1.9v2.8c0 .3.2.6.7.5A10 10 0 0 0 12 2z"/></svg>
      <span>View on GitHub</span>
    </a>
  </div>
  <p class="fine">Available for macOS and Linux</p>
  <div {id} class="bn-downloads dark" popover="auto" style:position-anchor="--{id}">
    <dl>
      <div>
        <dt>macOS</dt>
        <dd>
          <a href="{downloads}/Recur-macos-universal.dmg">.dmg</a>
          <span>12+, Apple Silicon and Intel</span>
        </dd>
      </div>
      {#each linuxBuilds as build (build.arch)}<div>
          <dt>Linux {build.label}</dt>
          <dd>
            {#each linuxFormats as format (format)}<a
                href="{downloads}/Recur-linux-{build.arch}.{format}"
                >.{format}</a
              >{/each}
          </dd>
        </div>{/each}
    </dl>
    <p>
      Linux needs GTK 4 and WebKitGTK 6.0 (Ubuntu 24.04+, Debian 13+). See the
      <a href="{docs}getting-started/install">install guide</a>.
    </p>
  </div>
{/snippet}

{#snippet brand()}
  <a href="#top" aria-label="Recur home">
    <img src={wordmark} alt="Recur" width="720" height="172" />
  </a>
{/snippet}

<div id="top">
  <a class="skip" href="#main">Skip to content</a>
  <header class="bn-nav wrap">
    {@render brand()}
    <nav aria-label="Main navigation">
      <a class="desktop" href="#product">Product</a>
      <a class="desktop" href="#workflows">Workflows</a>
      <a href={docs}>Docs</a>
      <a class="desktop" href="{docs}changelog">Changelog</a>
      <a class="bn-button small" href={visitor.download}>Download {@render arrow()}</a>
    </nav>
  </header>

  <main id="main">
    <section class="bn-hero">
      <div class="wrap">
        <h1>Coding agents,<br /><em>in parallel.</em></h1>
        <p class="lede">
          Run Claude Code, Codex, and more in the same repo without mixing
          their changes. Review and merge from one inbox.
        </p>
        {@render cta("bn-hero-downloads")}
      </div>
    </section>

    <section class="wrap bn-stage" id="product" aria-label="Explore Recur">
      <AppDemo />
      <ul class="bn-logos" aria-label="Supported agents">
        {#each agents as [provider, name] (provider)}
          <li><ProviderIcon {provider} />{name}</li>
        {/each}
        <li>+ OpenAI-compatible endpoints</li>
      </ul>
    </section>

    <section class="wrap section" id="workflows">
      <p class="eyebrow">01 / Autopilot</p>
      <header class="intro">
        <h2>One task. <span>A team of agents.</span></h2>
        <p>
          Start a workflow in chat or <a class="inline" href="{docs}concepts/schedules">on a schedule</a>.
          A reviewer checks each branch and sends issues back to the coder
          for fixes. You decide which issues must be resolved before Recur
          opens a pull request.
          <a href="{docs}concepts/workflows">Explore workflows →</a>
        </p>
      </header>
      <LoopFlow />
      <p class="follow-up">
        Once the PR is open, Recur can <a class="inline" href="{docs}concepts/pull-requests#automatic-fixes">fix failing checks automatically</a>,
        resolve conflicts, and respond to review comments.
      </p>
      <details>
        <summary>See a custom workflow in TOML</summary>
        <p>
          Set your own rules for opening a PR. This workflow checks for breaking
          API changes and sends the code back for fixes if <code>mise run check</code> fails.
          <a href="{docs}bundles/workflows">Write your own →</a>
        </p>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex (Keyboard users need to scroll this code sample.) -->
        <pre class="dark" tabindex="0" aria-label="Example custom workflow">{#each loopExample as token, i (i)}<span
            class="t-{token.kind}">{token.text}</span
          >{/each}</pre>
      </details>
    </section>

    <section class="wrap section review" id="review">
      <div>
        <p class="eyebrow">02 / Change briefs · In development</p>
        <h2>Would you merge this?</h2>
        <p>
          Start your review with a change brief. See what the agent built,
          what it missed, and what it changed without asking. Open the
          relevant code right in the brief.
        </p>
        <div class="choices" role="group" aria-label="Change brief views">
          {#each briefs as view (view.image)}
            <button type="button" aria-pressed={selected === view} onclick={() => (selected = view)}>
              {view.label}
              <span>{view.detail}</span>
            </button>
          {/each}
        </div>
        <p class="mobile-detail" aria-live="polite">{selected.detail}</p>
      </div>
      <a class="brief" href="/images/brief-{selected.image}.webp" aria-label="Enlarge {selected.label} in the change brief">
        <img src="/images/brief-{selected.image}.webp" width="1030" height="1454"
          alt="Webhook retries, {selected.label}. {selected.detail}" loading="lazy" />
      </a>
    </section>

    <section class="wrap section inbox">
      <div class="ask">
        <img src="/screenshots/inbox.png" loading="lazy" width="2880" height="1600"
          alt="Ask Recur lists seven workspaces, starts Dark mode, and passes a request to Checkout tests." />
      </div>
      <div>
        <p class="eyebrow">03 / Ask Recur</p>
        <h2>Seven workspaces. One conversation.</h2>
        <p>
          Ask Recur which agents are waiting on you and which PRs are ready
          to merge. Get one answer across projects without checking every chat.
        </p>
        <p>
          Start a new task or give a running agent more context.
          Recur reports back in the same conversation when the work is done.
        </p>
        <a href="{docs}concepts/inbox#ask-recur">Explore the Inbox →</a>
      </div>
    </section>

    <section class="wrap section remote" id="remote">
      <div>
        <p class="eyebrow">04 / Remote workspaces</p>
        <h2>Close your laptop. Keep going.</h2>
        <h3><a href="{docs}concepts/machines">Remote machines →</a></h3>
        <p>
          Run long tasks on an always-on Mac or Linux server.
          Check progress alongside your local work in the same inbox.
        </p>
        <h3><a href="{docs}concepts/sandboxes">Sandboxes →</a></h3>
        <p>
          Keep your logins out of the workspace and limit the agent’s network access.
          With an always-on host, agents can keep working while your laptop sleeps.
        </p>
        <h3><a href="{docs}concepts/phone">Recur on your phone →</a></h3>
        <p>
          Answer a question or approve a plan so an agent can keep working
          while you’re away. You can review the diff and merge from your phone, too.
        </p>
      </div>
      <MachineRoutes />
    </section>

    <section class="bn-close" id="download">
      <div class="wrap">
        <h2>Run <em>Recur.</em></h2>
        <p class="lede">
          Each task gets its own Git worktree. Start one without stashing
          your edits or switching branches.
        </p>
        {@render cta("bn-close-downloads")}
      </div>
    </section>
  </main>

  <footer class="wrap">
    {@render brand()}
    <nav aria-label="Footer">
      <a href={docs}>Docs</a>
      <a href="{docs}changelog">Changelog</a>
      <a href={github}>GitHub</a>
      <a href={x}>X</a>
      <a href={telegram}>Telegram</a>
    </nav>
  </footer>
</div>

<style>
  .wrap {
    width: min(84%, 1192px);
    margin-inline: auto;
  }
  .skip {
    position: absolute;
    top: -100px;
    left: 16px;
    padding: 12px;
    background: var(--bg);
    z-index: 1;
  }
  .skip:focus { top: 10px; }
  .bn-nav, footer, nav, .bn-actions, .bn-button, .split {
    display: flex;
    align-items: center;
  }
  .bn-nav, footer {
    justify-content: space-between;
    height: 94px;
  }
  .bn-nav img, footer img {
    width: 120px;
    height: auto;
    filter: brightness(.1);
  }
  nav {
    gap: clamp(18px, 2.7vw, 42px);
    font-size: 15px;
    font-weight: 550;
  }
  nav a:not(.bn-button):hover, summary:hover { color: #b53005; }
  .bn-button {
    gap: 9px;
    justify-content: center;
    height: 52px;
    padding-inline: 20px;
    font-size: 16px;
    font-weight: 650;
    letter-spacing: -.02em;
    border-radius: 9px;
  }
  .small {
    height: 40px;
    font-size: 14px;
    padding-inline: 17px;
    background: var(--text);
    color: var(--bg);
  }
  .small:hover { background: #403e38; }
  .bn-actions {
    gap: 14px;
    margin-top: 32px;
    flex-wrap: wrap;
  }
  .split {
    background: #d93708;
    color: white;
    border-radius: 9px;
    box-shadow: inset 0 0 0 1px #99260026, 0 2px 3px #8e2d081c;
  }
  .split a { border-radius: 9px 0 0 9px; }
  .split button {
    border-left: 1px solid #ffffff59;
    width: 44px;
    align-self: stretch;
    display: grid;
    place-items: center;
    border-radius: 0 9px 9px 0;
  }
  .split > :hover { background: #0002; }
  .github {
    border: 1px solid #201f1b4a;
    background: var(--bg);
  }
  .github:hover { background: #fff; }
  .fine {
    margin-top: 14px;
    color: var(--muted);
    font-size: 13px;
  }
  .bn-downloads {
    margin: auto;
    width: min(380px, calc(100vw - 32px));
    padding: 16px 18px;
    border: 1px solid var(--line-bright);
    border-radius: 12px;
    text-align: left;
    box-shadow: 0 12px 32px #0008;
  }
  @media (min-width: 820px) {
    @supports (anchor-name: --a) {
      .bn-downloads {
        inset: auto;
        top: anchor(bottom);
        left: anchor(left);
        margin: 8px 0;
        position-try-fallbacks: flip-block, flip-inline;
      }
    }
  }
  .bn-downloads dl > div {
    display: grid;
    grid-template-columns: 96px 1fr;
    align-items: center;
    padding: 8px 0;
    border-bottom: 1px solid var(--line);
  }
  .bn-downloads dt {
    font-size: 13px;
    font-weight: 600;
  }
  .bn-downloads dd {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 8px;
  }
  .bn-downloads dd a {
    padding: 4px 9px;
    border: 1px solid var(--line-bright);
    border-radius: 6px;
    font: 12px var(--mono);
  }
  .bn-downloads dd a:hover {
    border-color: var(--amber);
    color: var(--amber);
  }
  .bn-downloads span,
  .bn-downloads p {
    font-size: 12px;
    color: var(--muted);
  }
  .bn-downloads p {
    margin-top: 10px;
    line-height: 1.5;
  }
  .bn-downloads p a {
    color: var(--text);
    text-decoration: underline;
  }

  .bn-hero, .bn-close {
    position: relative;
    isolation: isolate;
  }
  .bn-hero {
    padding-block: clamp(42px, 4vw, 66px) clamp(54px, 4.6vw, 76px);
  }
  .bn-hero::before, .bn-close::before {
    content: "";
    position: absolute;
    z-index: -1;
    right: 0;
    bottom: -36px;
    width: min(55%, 840px);
    height: 100%;
    background: url("/images/cranes.webp") center / 100% 100%;
    mask-image: linear-gradient(to right, transparent, black 12%),
      linear-gradient(transparent, black 8%, black 89%, transparent);
    mask-composite: intersect;
    pointer-events: none;
  }
  h1, h2 {
    font-size: clamp(52px, 6.25vw, 90px);
    font-weight: 650;
    letter-spacing: -.065em;
    line-height: 1;
  }
  em {
    font-family: "Newsreader", Georgia, serif;
    font-weight: 450;
    letter-spacing: -.008em;
    font-size: 1.1em;
    color: var(--accent);
  }
  h1 em {
    display: inline-block;
    margin-top: .16em;
  }
  .lede {
    margin-top: 8px;
    max-width: min(44%, 510px);
    font-size: clamp(17px, 1.48vw, 21px);
    letter-spacing: -.02em;
    line-height: 1.5;
    color: #45433e;
  }
  .bn-stage {
    position: relative;
    scroll-margin-top: 32px;
  }
  .bn-logos, .bn-logos li {
    display: flex;
    align-items: center;
    justify-content: center;
  }
  .bn-logos {
    list-style: none;
    flex-wrap: wrap;
    gap: 18px 3vw;
    margin-top: 56px;
    border-block: 1px solid var(--line);
    padding: 36px 0;
    font-size: 18px;
    font-weight: 600;
    letter-spacing: -.03em;
  }
  .bn-logos li { gap: 10px; }
  .bn-logos li:last-child {
    color: var(--muted);
    font-size: 15px;
    font-weight: 500;
  }
  .bn-logos :global(svg) { width: 24px; height: 24px; }
  .section {
    padding-block: clamp(64px, 7vw, 108px);
    border-bottom: 1px solid var(--line);
  }
  .eyebrow {
    color: #ad340e;
    text-transform: uppercase;
    font: 13px var(--mono);
    letter-spacing: .08em;
    margin-bottom: 26px;
  }
  h2 { font-size: clamp(42px, 4.6vw, 66px); }
  .section h2 {
    font-size: clamp(34px, 4vw, 56px);
    line-height: 1.06;
    letter-spacing: -.055em;
    text-wrap: balance;
  }
  .intro h2 span { display: inline-block; }
  .intro, .review, .inbox, .remote {
    display: grid;
    grid-template-columns: 1fr 1.25fr;
    gap: 6%;
    align-items: center;
  }
  .section p:not(.eyebrow) {
    font-size: 18px;
    line-height: 1.6;
    letter-spacing: -.015em;
    color: var(--muted);
  }
  .section p a:not(.inline), .inbox a {
    display: block;
    width: fit-content;
    font-size: 16px;
    color: var(--text);
    font-weight: 600;
    margin-top: 14px;
  }
  .section a:hover, .inline { text-decoration: underline; text-underline-offset: 4px; }
  .inline { color: var(--text); text-decoration-color: var(--accent); }
  .inline:hover { color: #b53005; }
  .follow-up { margin-top: 24px; }
  details { margin-top: 24px; }
  summary { cursor: pointer; font-weight: 600; }
  details p { margin: 16px 0; max-width: 620px; }
  pre {
    padding: 24px;
    border-radius: 12px;
    overflow: auto;
    max-height: 400px;
    font: 14px/1.6 var(--mono);
  }
  .t-comment { color: var(--faint); }
  .t-table, .t-literal { color: var(--amber); }
  .t-key { color: #c4a0f5; }
  .t-string { color: #9fe3b5; }
  .review p:not(.eyebrow), .inbox p:not(.eyebrow) { margin-top: 20px; }
  .choices { margin-top: 32px; }
  .choices button {
    display: block;
    width: 100%;
    text-align: left;
    padding: 14px 0 14px 22px;
    border-left: 3px solid var(--line);
    font-size: 20px;
    font-weight: 650;
    letter-spacing: -.03em;
  }
  .choices button:hover, .choices [aria-pressed="true"] { color: #b53005; }
  .choices [aria-pressed="true"] { border-color: var(--accent); }
  .choices span {
    display: block;
    margin-top: 4px;
    color: var(--muted);
    font: 16px/1.55 var(--ui);
    letter-spacing: -.01em;
  }
  .mobile-detail { display: none; }
  .brief, .ask {
    display: block;
    overflow: hidden;
    width: 100%;
    margin-inline: auto;
    border-radius: 14px;
    box-shadow: 0 16px 40px -12px #30241747;
  }
  .brief { max-width: 515px; cursor: zoom-in; }
  .brief img { height: auto; }
  .inbox { grid-template-columns: 1fr 1.4fr; }
  .ask {
    max-width: 360px;
    aspect-ratio: 678/1260;
    background: #141414;
  }
  .ask img {
    max-width: none;
    width: calc(2880 / 678 * 100%);
    height: auto;
    transform: translate(-19.5%, -4.8%);
  }
  .remote { grid-template-columns: 1fr 1.12fr; }
  .remote h3 {
    margin: 26px 0 4px;
    font-size: 20px;
    font-weight: 650;
    letter-spacing: -.03em;
  }
  .bn-close {
    overflow: hidden;
    padding-block: 100px;
  }
  .bn-close::before {
    bottom: 0;
    height: 100%;
    background: url("/images/return.webp") right 75% / cover;
    mask-image: linear-gradient(to right, transparent, black 32%);
  }
  footer { border-top: 1px solid var(--line); }
  footer img { width: 90px; }
  @media (min-width: 1690px) {
    .bn-hero::before, .bn-close::before {
      right: calc(50% - 845px);
      mask-image: linear-gradient(to right, transparent, black 12% 82%, transparent),
        linear-gradient(transparent, black 8%, black 89%, transparent);
    }
  }
  @media (max-width: 1120px) {
    .wrap { width: 89%; }
    .bn-hero::before { bottom: -24px; height: min(91%, 38vw); }
    .bn-button:not(.small) { font-size: 14px; padding-inline: 14px; height: 46px; }
    .bn-actions { gap: 10px; }
  }
  @media (max-width: 899px) {
    .desktop { display: none; }
    .bn-hero, .bn-close {
      padding: 40px 0 calc(55vw + 24px);
      text-align: center;
    }
    .bn-hero::before, .bn-close::before {
      width: 100%;
      height: auto;
      aspect-ratio: 1.5;
      bottom: -6vw;
      mask-image: linear-gradient(transparent, black 9% 90%, transparent);
    }
    .lede { max-width: 490px; margin: 10px auto 0; }
    .bn-actions { justify-content: center; margin-top: 24px; }
    .intro, .review, .inbox, .remote { grid-template-columns: 1fr; gap: 28px; }
    .choices { display: flex; gap: 4px; }
    .choices button {
      text-align: center;
      border-left: 0;
      border-bottom: 3px solid var(--line);
      font-size: clamp(13px, 3.6vw, 16px);
      padding: 10px 0;
      white-space: nowrap;
    }
    .choices span { display: none; }
    .mobile-detail { display: block; min-height: 4.8em; }
    .ask { order: 1; }
    .bn-logos { margin-top: 32px; gap: 14px 24px; font-size: 15px; }
    .bn-logos :global(svg) { width: 20px; height: 20px; }
    .section p:not(.eyebrow) { font-size: 16px; }
    .bn-close::before { bottom: 0; mask-image: linear-gradient(transparent 9%, black 28%); }
    footer { flex-direction: column; height: auto; gap: 24px; padding-block: 32px; }
    footer nav { flex-wrap: wrap; justify-content: center; }
  }
  @media (min-width: 900px) and (max-width: 1050px), (max-width: 560px) {
    .github span { display: none; }
    .bn-button.github { width: 46px; padding: 0; }
  }
  @media (max-width: 560px) {
    .bn-nav { height: 72px; }
    .bn-nav img { width: 92px; }
    nav { font-size: 14px; gap: 16px; }
    .small { font-size: 13px; gap: 5px; padding-inline: 12px; height: 36px; }
    h1 { font-size: min(12.6vw, 64px); }
    .lede { font-size: 16px; }
  }
</style>
