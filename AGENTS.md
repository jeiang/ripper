# Agent instructions

ripper builds `rip`, a Linux trash CLI that follows the freedesktop.org Trash spec and handles
btrfs subvolumes and bind mounts (NixOS impermanence). Design: docs/design.md.

## Commands
- `just build`, `just test` (Linux: unit and bwrap sandbox tests), `just check` (clippy -D warnings, rustfmt), `just fmt`
- From macOS: `just artemis check` and `just artemis test`.

## Rules
- Linux only. clippy and tests count only when they ran on Linux (artemis or CI).
- Every test that runs `rip` runs it in the bwrap sandbox (tests/common). Never run put,
  restore, empty or purge against a real home, real trash or /mnt/Mumei while developing.
- Keep the invariants in docs/design.md §0. Never use std::fs::remove_dir_all or
  std::fs::rename in trash code. A change to a destructive path needs a test of its failure path.
- A behavior change updates docs/design.md in the same commit.
- A change to the command line (a subcommand, flag, value or parse rule) updates all three
  hand-written completions (completions/rip.fish, completions/rip.bash, completions/_rip) and
  tests/completions.rs in the same commit.
- Never run doas or sudo on artemis.
- Conventional Commits, one per working checkpoint. A change reaches main through a pull
  request, merged once `just check` and `just test` pass on Linux.

## Release
- Every user-facing change (behavior, command line, completions, package, config) adds one
  line under `## [Unreleased]` in CHANGELOG.md, in the same commit.
- Every pull request that changes what users get is a release: patch for fixes, minor for
  features, major for breaking changes. Make it on the branch with `just release VERSION` (an
  agent sets `RELEASE_TRAILER` to its Co-Authored-By line), merge the pull request with a merge
  commit so the tag stays on main, wait for CI on main to go green, then
  `git push origin vX.Y.Z` (the tag triggers .github/workflows/release.yml).
- A pull request that touches only docs, tests or CI keeps its line(s) under
  `## [Unreleased]` and makes no release.
