-- 0023_workspace_owner: who owns a workspace (docs/places.md). No row is an
-- owner at generation 0. A row outlives its workspace, so a machine that gave
-- one away keeps saying where it went and takes no older generation back.

CREATE TABLE workspace_owner (
	workspace_id  TEXT PRIMARY KEY,
	generation    INTEGER NOT NULL,
	-- owner: this machine. released: handed to place. lost: place recovered it
	-- from a save while this machine was away.
	state         TEXT NOT NULL CHECK (state IN ('owner', 'released', 'lost')),
	place_machine TEXT NOT NULL DEFAULT '',
	place_name    TEXT NOT NULL DEFAULT '',
	-- The save that was true when it changed hands.
	digest        TEXT NOT NULL DEFAULT '',
	changed_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
