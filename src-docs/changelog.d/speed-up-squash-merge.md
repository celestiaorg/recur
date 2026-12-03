### Changed

- Squash-merging a workspace with one commit and no PR is faster: it uses that commit's subject instead of waiting for a generated one. A subject that is over 80 characters, or breaks the project's Conventional Commits setting, is still rewritten.
