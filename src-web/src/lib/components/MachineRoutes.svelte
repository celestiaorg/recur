<script lang="ts">
  const routes = [
    { flight: "M280 64 C157 23 68 75 72 201", update: "M72 316 C90 401 150 446 280 442" },
    { flight: "M280 64 C218 113 334 119 280 185", update: "M280 327 C327 356 233 368 280 410" },
    { flight: "M280 64 C403 23 492 75 488 197", update: "M488 316 C470 401 410 446 280 442" },
  ];
  const sendAt = (i: number) => 2.8 + i * 0.65;
  let root: HTMLElement;
  let visible = $state(false);
  let paused = $state(false);
  let finished = $state(false);
  let run = $state(0);

  $effect(() => {
    const observer = new IntersectionObserver(([entry]) => {
      visible = entry.intersectionRatio >= 0.4;
    }, { threshold: 0.4 });
    observer.observe(root);
    return () => observer.disconnect();
  });

  function toggle() {
    if (finished) {
      run++;
      finished = false;
      paused = false;
    } else {
      paused = !paused;
    }
  }
</script>

<div class="routes" bind:this={root} class:paused={paused || !visible}>
  {#key run}
  <svg viewBox="0 0 560 520" role="img" aria-label="Agents run on a remote Mac, in a sandbox, and on a Linux server. Each sends an update to one inbox on your phone.">
    <defs>
      <pattern id="etch" width="4" height="4" patternUnits="userSpaceOnUse">
        <path d="M0 4 4 0" stroke="#817b6e" stroke-width=".8"/>
      </pattern>
    </defs>

    {#each routes as { flight, update }, i (flight)}
      <path d="{flight} {update}" fill="none" stroke="#928977" stroke-width="1.6" stroke-dasharray="5 6"/>
      <g class="flight" style:offset-path={'path("' + flight + '")'} style:--takeoff="{i * 0.35}s">
        <g transform={i === 0 ? "scale(-1 1)" : undefined}>
          <path fill="#bd2f09" d="M-36 6 -9 2 2 13 -13 10Z"/>
          <path fill="#f35c16" d="M-11 2 21 -21 9 5 -4 11Z"/>
          <path fill="#a32709" d="M-3 13 26 -6 10 12Z"/>
          <path fill="#ed4109" d="M-8 6 26 -6 7 9 -13 18Z"/>
          <path fill="#be2908" d="M26 -6 31 -5 37 1Z"/>
          <g class="wing">
            <path fill="#ff7424" d="M-32 -23 -4 -6 5 10 -19 2Z"/>
            <path fill="#e33a04" d="M-32 -23 5 10 -12 18 -19 2Z"/>
          </g>
          <path fill="#992002" d="M-12 18 -9 6 5 10Z"/>
        </g>
      </g>
      <g class="update" style:offset-path={'path("' + update + '")'} style:animation-delay="{sendAt(i)}s">
        <circle r="11" fill="var(--accent)" opacity=".15"/>
        <circle r="5" fill="var(--accent)"/>
      </g>
    {/each}

    <g stroke="currentColor" stroke-width="2" stroke-linejoin="round" fill="var(--bg)">
      <g transform="translate(280 64)">
        <rect x="-42" y="-31" width="84" height="55" rx="5"/>
        <rect x="-36" y="-25" width="72" height="43" rx="1" fill="#2d2c28"/>
        <path d="M-26 -14l6 5-6 5m10 0h10" fill="none" stroke="#ff8248"/>
        <path d="M-53 24H53L47 30H-47Z"/>
        <path d="M-11 25H11"/>
      </g>
      <g transform="translate(72 243)">
        <path d="M-39 -1 Q-39 -6 -31 -10L-8 -21Q0 -25 8 -21L31 -10Q39 -6 39 -1V12Q39 16 32 19L8 30Q0 34 -8 30L-32 19Q-39 16 -39 12Z"/>
        <path d="M-39 0 0 19 39 0V12Q39 16 32 19L8 30Q0 34 -8 30L-32 19Q-39 16 -39 12Z" fill="url(#etch)"/>
        <path d="M-39 0 0 19V32L-39 16Z" fill="#34332e"/>
        <circle cx="-11" cy="20" r="2" stroke="none" fill="#ff8248"/>
      </g>
      <g transform="translate(280 248)">
        <path d="M0 -43 39 -21V21L0 43 -39 21V-21Z" stroke-dasharray="4 4" stroke="#ad927a"/>
        <path d="M0 -32 29 -16V16L0 32 -29 16V-16Z"/>
        <path d="M0 0 29 -16V16L0 32Z" fill="url(#etch)"/>
        <path d="M0 0 -29 -16V16L0 32Z" fill="#34332e"/>
        <path d="M-15 -24 14 -8V5" stroke="var(--accent)" fill="none" stroke-width="4"/>
      </g>
      <g transform="translate(488 248)">
        {#each [8, -12, -32] as y (y)}
          <rect x="-35" {y} width="70" height="18" rx="4"/>
          <path d="M-26 {y + 9}h25" stroke-width="5"/>
          <circle cx="24" cy={y + 9} r="3" fill="var(--accent)" stroke="none"/>
        {/each}
      </g>
      <g transform="translate(280 440)">
        <rect x="-24" y="-42" width="48" height="84" rx="9" fill="#34332e"/>
        <rect x="-21" y="-39" width="42" height="78" rx="7"/>
        <path d="M-8 -34H8M-6 34H6" stroke-linecap="round"/>
        <path d="M-12 -15 -7 -24H7L12 -15V-9H-12ZM-12 -15H-5L-2 -12H2L5 -15H12" fill="none"/>
        {#each routes as route, i (route.flight)}
          <g class="message" style:animation-delay="{sendAt(i) + 1.1}s" onanimationend={() => { if (i === routes.length - 1) finished = true; }}>
            <circle cx="-11" cy={i * 11} r="3" stroke="none" fill="var(--accent)"/>
            <path d="M-4 {i * 11}h16" stroke-linecap="round"/>
          </g>
        {/each}
      </g>
    </g>
    <g text-anchor="middle" fill="currentColor" font-size="17" font-weight="600">
      <text x="280" y="21">Laptop</text>
      <text x="72" y="302">Mac</text>
      <text x="280" y="314">Sandbox</text>
      <text x="488" y="302">Linux server</text>
      <text x="280" y="510">One inbox</text>
    </g>
  </svg>
  {/key}
  <button type="button" onclick={toggle} aria-label="{finished ? 'Replay' : paused ? 'Play' : 'Pause'} crane animation">
    <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
      {#if finished}
        <path d="M2 2v5h5M2 7a6 6 0 1 1 1 5" fill="none" stroke="currentColor" stroke-width="2" />
      {:else}
        <path d={paused ? "M3 1 15 8 3 15Z" : "M3 2h4v12H3zM10 2h4v12h-4z"} />
      {/if}
    </svg>
  </button>
</div>

<style>
  .routes {
    position: relative;
    width: 100%;
    max-width: 590px;
    margin-inline: auto;
  }
  .routes > svg { display: block; width: 100%; }
  .flight { offset-rotate: 0deg; offset-distance: 100%; }
  .update { opacity: 0; }
  button {
    position: absolute;
    right: 0;
    bottom: 0;
    width: 40px;
    height: 40px;
    border-radius: 50%;
    border: 1px solid var(--line);
    display: grid;
    place-items: center;
  }
  button:hover { background: #201f1b0d; }
  @media (prefers-reduced-motion: no-preference) {
    .flight { animation: land 2s ease-in-out var(--takeoff) both; }
    .wing { transform-origin: 5px 10px; animation: fold .65s ease-in-out var(--takeoff) 3; }
    .update { animation: send 1.15s ease-in-out both; }
    .message { animation: arrive .3s ease-out both; }
    .paused svg * { animation-play-state: paused; }
  }
  @keyframes land {
    from { offset-distance: 0%; }
  }
  @keyframes fold {
    50% { transform: scaleY(.6); }
  }
  @keyframes send {
    0% { offset-distance: 0%; opacity: 0; }
    12%, 90% { opacity: 1; }
    100% { offset-distance: 100%; opacity: 0; }
  }
  @keyframes arrive {
    from { opacity: 0; transform: translateY(4px); }
  }
  @media (prefers-reduced-motion: reduce) {
    button { display: none; }
  }
  @media (max-width: 560px) {
    text { font-size: 21px; }
  }
</style>
