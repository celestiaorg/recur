### Changed

- Agent chats no longer push most work into child workspaces. The agent is told when a child pays off (independent tasks that can run in parallel, or work that would flood the chat's context) and does the rest in the chat.
- Agents match the comment density of the code they edit instead of avoiding comments by default. Changelog and narration comments are still ruled out.
- In a review loop, the Coder and the Reviewer see which round they are on, the round cap, and what happens at the cap.
- Simplify and the built-in workflow prompts drop emphasis that newer models do not need.
