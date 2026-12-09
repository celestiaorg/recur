### Added

- Pair a phone without Tailscale or port forwarding. `recur host pair --kind phone`, or **Pair a phone** in Settings > Machines, shows a QR code for Recur's page on recur.build. The phone reaches your computer through a relay that sees only encrypted traffic. Notifications work there too.
- One phone page can hold several computers. Switch between them in its settings.
- `remoteRelay` sets a self-hosted relay, or `off` to keep phones on Tailscale only.
