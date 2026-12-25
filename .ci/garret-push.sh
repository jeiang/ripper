#!/usr/bin/env bash
# Pushes store paths to garret. A failed push fails the job: nothing depends on
# the jobs that run it (release.yml's garret job, ci.yml's push job), so a cache
# outage turns that job red without blocking the GitHub release or the other
# checks.
set -euo pipefail

# The garret client every workflow pushes with, pinned once here so ci.yml
# and release.yml cannot drift onto different clients. It retries and gives up
# on a stalled upload by itself.
exec nix run "github:jeiang/garret/d1ef6a41f2fa50c6a7fb712ecb55e9372b2090df#garret" -- --config .ci/garret.toml push "$@"
