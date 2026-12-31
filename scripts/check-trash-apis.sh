#!/usr/bin/env bash
set -euo pipefail
if grep -RInE 'std::fs::(remove_dir_all|rename)\b' src --include='*.rs' >&2; then
  echo "trash code must not call std::fs::remove_dir_all or std::fs::rename" >&2
  exit 1
fi
