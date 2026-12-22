<script lang="ts">
  import { MediaQuery } from "svelte/reactivity";

  const steps = [
    ["Plan", "The planner splits the task into three parts. Recur creates a branch and worktree for each."],
    ["Build", "Three agents work in parallel on the retry logic, the database schema, and the deliveries page."],
    ["Review", "A reviewer spots an off-by-one error. The worker could send a sixth request."],
    ["Fix", "The coder fixes the retry limit while the other two branches merge. The reviewer checks the fix."],
    ["Open PR", "After a final review of all three changes, Recur opens PR #61. You decide whether to merge."],
  ];
  const branches = [
    ["Attempt history", "Planned", "Coding", "Reviewing", "Merged", "Merged"],
    ["Retry worker", "Planned", "Coding", "1 finding", "Fixing", "Merged"],
    ["Deliveries page", "Planned", "Coding", "Reviewing", "Merged", "Merged"],
  ];
  const duration = 4000;
  const reduced = new MediaQuery("prefers-reduced-motion: reduce");
  let step = $state(reduced.current ? steps.length - 1 : 0);
  let paused = $state(false);
  let visible = $state(false);
  let root: HTMLElement;

  $effect(() => {
    const observer = new IntersectionObserver(([entry]) => {
      visible = entry.intersectionRatio >= 0.35;
    }, { threshold: 0.35 });
    observer.observe(root);
    return () => observer.disconnect();
  });

  $effect(() => {
    if (paused || !visible || reduced.current) return;
    const next = (step + 1) % steps.length;
    const timer = setTimeout(() => (step = next), duration);
    return () => clearTimeout(timer);
  });
</script>

{#snippet wires(returning: boolean)}
  <svg viewBox="0 0 100 300" preserveAspectRatio="none" aria-hidden="true" class:returning>
    {#each branches as branch, i (branch[0])}
      {@const y = 50 + i * 100}
      {@const d = returning
        ? `M0 ${y} C60 ${y} 40 150 100 150`
        : `M0 150 C60 150 40 ${y} 100 ${y}`}
      <path {d} />
      {#if !returning || branch[step + 1] === "Merged"}
        <path {d} class="signal" />
        {#if returning || step < 2 || branch[step + 1] === "Fixing"}
          <path {d} class="flowing" style:animation-delay="{i * 0.16}s" />
        {/if}
      {/if}
    {/each}
  </svg>
{/snippet}

<div class="run dark" bind:this={root} style:--duration="{duration}ms" class:paused={paused || !visible} role="group" aria-label="Example workflow">
  <div class="prompt">
    <div><code>/to-a-pr</code> Retry failed webhooks. Stop after five attempts.</div>
    {#if !reduced.current}
      <button type="button" class="play" onclick={() => (paused = !paused)}>
        <svg viewBox="0 0 16 16" width="14" height="14" fill="currentColor" aria-hidden="true">
          <path d={paused ? "M3 1 15 8 3 15Z" : "M3 2h4v12H3zM10 2h4v12h-4z"} />
        </svg>
        {paused ? "Play" : "Pause"}
      </button>
    {/if}
  </div>

  <div class="tree" aria-hidden="true">
    <div class="node">
      <svg viewBox="0 0 24 24"><path d="m2 7 10-5 10 5-10 5zM2 12l10 5 10-5M2 17l10 5 10-5"/></svg>
      <span>Plan</span>
    </div>
    {@render wires(false)}
    <div class="branches">
      {#each branches as branch (branch[0])}
        {@const status = branch[step + 1]}
        <div class="branch" data-status={status}>
          <svg viewBox="0 0 24 24"><circle cx="6" cy="18" r="3"/><circle cx="18" cy="6" r="3"/><path d="M6 3v12m0 0c0-6 12 0 12-6"/></svg>
          {branch[0]}
          <small>{status}</small>
        </div>
      {/each}
    </div>
    {@render wires(true)}
    <div class="node end" class:open={step === steps.length - 1}>
      <svg viewBox="0 0 24 24"><circle cx="5" cy="5" r="2.5"/><circle cx="5" cy="19" r="2.5"/><circle cx="19" cy="19" r="2.5"/><path d="M5 8v8m14 0V9q0-4-4-4h-4l3-3m-3 3 3 3"/></svg>
      <span>{step === steps.length - 1 ? "PR #61" : "PR"}</span>
    </div>
  </div>

  <div class="steps" role="group" aria-label="Workflow steps">
    {#each steps as [label], i (label)}
      <button
        type="button"
        aria-pressed={step === i}
        class:past={step > i}
        onclick={() => { step = i; paused = true; }}
      >{label}</button>
    {/each}
  </div>
  <div class="caption" aria-live={paused || reduced.current ? "polite" : "off"}>
    {#each steps as [label, caption], i (label)}
      <span class:current={step === i}>{caption}</span>
    {/each}
  </div>
</div>

<style>
  .run {
    margin-top: 40px;
    border-radius: 16px;
    overflow: hidden;
    --pad: clamp(14px, 3vw, 40px);
    --green: #96deb2;
  }
  .prompt, .play, .node, .branch {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .prompt {
    justify-content: space-between;
    padding: 18px var(--pad);
    background: var(--pane);
    border-bottom: 1px solid var(--line);
  }
  code { color: var(--amber); margin-right: 6px; }
  .play {
    justify-content: center;
    min-width: 86px;
    padding: 7px 10px;
    font-size: 14px;
    border: 1px solid var(--line-bright);
    border-radius: 8px;
  }
  .play:hover { background: var(--pane-2); }
  .tree {
    display: grid;
    align-items: center;
    grid-template-columns: auto 1fr min(45%, 350px) 1fr auto;
    grid-template-rows: 258px;
    padding: 42px 8%;
    background: radial-gradient(#ffffff14 .8px, transparent 1px) center / 16px 16px;
  }
  .tree > svg {
    width: 100%;
    min-width: 0;
    height: 100%;
    fill: none;
    stroke: #464644;
    stroke-width: 1.6;
    color: var(--amber);
  }
  .tree > svg path { vector-effect: non-scaling-stroke; }
  .tree > .returning { color: var(--green); }
  .signal { stroke: currentColor; opacity: .62; }
  .flowing {
    stroke: currentColor;
    stroke-width: 4;
    stroke-linecap: round;
    stroke-dasharray: 12 248;
    animation: travel 1.8s linear infinite;
  }
  @keyframes travel { to { stroke-dashoffset: -260; } }
  .node, .branch {
    border: 1px solid var(--line-bright);
    background: var(--pane);
    border-radius: 12px;
    font-weight: 600;
    transition: background-color .3s, border-color .3s, box-shadow .3s, color .3s;
  }
  .node {
    width: 124px;
    height: 58px;
    justify-content: center;
    color: var(--amber);
    border-color: currentColor;
  }
  .end { color: var(--muted); border-color: var(--line-bright); }
  .open { color: var(--green); border-color: currentColor; box-shadow: 0 0 28px #96deb224; }
  .node svg, .branch svg {
    width: 21px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.75;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .branches { display: grid; grid-template-rows: repeat(3, 1fr); height: 100%; align-items: center; }
  .branch {
    --status: var(--amber);
    padding: 0 20px;
    height: 65px;
    border-color: color-mix(in srgb, var(--status) 48%, transparent);
  }
  [data-status="Planned"] { --status: var(--muted); }
  [data-status="Reviewing"] { --status: var(--cyan); }
  [data-status="1 finding"] {
    --status: var(--coral);
    box-shadow: 0 0 24px #f8717124;
    background: #311f1e;
  }
  [data-status="Merged"] { --status: var(--green); }
  .branch svg { color: var(--muted); }
  small {
    display: flex;
    align-items: center;
    gap: 8px;
    font: 13px var(--mono);
    color: var(--status);
    margin-left: auto;
  }
  small::before {
    content: "";
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: currentColor;
  }
  :is([data-status="Coding"], [data-status="Reviewing"], [data-status="Fixing"]) small::before {
    animation: pulse 1.4s infinite;
  }
  @keyframes pulse {
    from { box-shadow: 0 0 0 0 currentColor; }
    to { box-shadow: 0 0 0 7px transparent; }
  }
  .paused .flowing, .paused small::before { animation-play-state: paused; }
  @media (prefers-reduced-motion: reduce) {
    .flowing { display: none; }
  }
  .steps {
    display: grid;
    grid-template-columns: repeat(5, 1fr);
    margin-inline: var(--pad);
    gap: 4px;
  }
  .steps button {
    position: relative;
    border-top: 3px solid var(--line);
    color: var(--muted);
    font-weight: 600;
    padding: 14px 0;
  }
  .steps button:hover { color: var(--text); }
  .steps .past { border-color: #ff855e70; }
  .steps [aria-pressed="true"] { color: var(--amber); border-color: currentColor; }
  @media (prefers-reduced-motion: no-preference) {
    .run:not(.paused) .steps [aria-pressed="true"] { border-color: #ff855e44; }
    .run:not(.paused) .steps [aria-pressed="true"]::before {
      content: "";
      position: absolute;
      inset: -3px 0 auto;
      height: 3px;
      background: var(--amber);
      transform-origin: left;
      animation: progress var(--duration) linear;
    }
  }
  @keyframes progress { from { transform: scaleX(0); } }
  .caption {
    display: grid;
    padding: 6px var(--pad) 30px;
    text-align: center;
    text-wrap: balance;
    color: var(--muted);
  }
  .caption span { grid-area: 1/1; visibility: hidden; }
  .caption .current { visibility: visible; }
  @media (max-width: 960px) {
    .tree { padding: 24px 4%; grid-template-columns: auto 1fr min(58%, 316px) 1fr auto; }
    .node { width: 90px; }
    .branch { padding: 0 12px; }
  }
  @media (max-width: 640px) {
    .prompt, .caption { font-size: 14px; }
    .steps button, .play { font-size: 12px; }
    .steps { grid-template-columns: repeat(4, 1fr) 1.2fr; }
    .play { min-width: 72px; gap: 5px; }
    .tree { padding: 12px; }
    .node { flex-direction: column; gap: 3px; font: 10px var(--mono); width: 40px; }
    .branch { flex-direction: column; justify-content: center; gap: 3px; font-size: 14px; padding: 0; }
    .branch svg { display: none; }
    small { margin-left: 0; font-size: 12px; }
  }
</style>
