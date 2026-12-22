# Splash page

Run `pnpm run dev` or `pnpm run build` from `src-web` (requires pnpm). Run
`mise run test:splash` from the repository root to build and browser-test it.

The homepage is `src/App.svelte`. The download targets, demo captions, and
workflow example live in `src/lib/site.svelte.ts`. `LoopFlow.svelte` illustrates an
Autopilot run on the webhook retries example. The change brief preview uses
lossless crops of the desktop app's Inbox pane from the change brief branch
(`public/images/brief-*.webp`, 1030×1454 at 1850,146 in a 2880×1600 capture).
These are separate from the regular splash capture set.

`AppDemo.svelte` lets visitors switch between real captures. On wide screens
it also lays clickable areas over the app. Check those areas after a recapture
that moves the sidebar or a toolbar. On narrow screens, tapping the capture
opens a full-size, scrollable view through `ProductScreenshot.svelte`.

The screenshots in `public/screenshots` are committed. `mise run capture:splash`
recaptures them from the desktop app on the typed service fakes over the demo story in
`crates/desktop/examples/capture/dataset.json`, one fresh process per screen, in
the Charcoal theme at 2x (macOS with a Retina display). Edit that dataset to
change what the screenshots show.
