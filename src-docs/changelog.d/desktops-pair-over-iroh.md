### Added

- Pair two desktops by pasting one link. **Pair a desktop** shows a link to copy, and **Add machine…** takes it under **It already runs Recur**. The machines connect through an encrypted relay, directly when your networks allow it, with nothing to set up. `recur host pair` prints the same link, and `recur host join` takes it.
- Use a paid relay from iroh.computer, or your own `iroh-relay` with a token: **Settings > Machines > Relay**. Phones and desktops paired after that use it.

### Changed

- **Settings > Machines** reads in order: allow remote control, pair a device, the relay, and a Tailscale address for those who use one. Address and code moved behind **Connect by address instead**.
- A wrong or expired code says to make a new one on that machine.
