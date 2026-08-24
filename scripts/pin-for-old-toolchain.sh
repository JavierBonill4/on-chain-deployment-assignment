#!/usr/bin/env bash
# Pin every transitive dependency that has moved to Rust edition 2024 or an MSRV
# above 1.79, so the tree builds on older Solana platform-tools.
#
# Only needed if `anchor build` fails with:
#   feature `edition2024` is required
#
# The real fix is a newer toolchain (see README). This makes an old one work.
set -euo pipefail

pin() { # pin <name> <target-version>
  local name="$1" want="$2"
  # `cargo update -p name` is ambiguous when two majors are in the graph, so
  # fall back to the fully-qualified spec cargo suggests.
  if cargo update -p "$name" --precise "$want" 2>/dev/null; then
    echo "  pinned $name -> $want"
    return
  fi
  local spec
  spec=$(cargo update -p "$name" --precise "$want" 2>&1 \
         | grep -oE "${name}@[0-9][0-9.]*" | tail -1 || true)
  if [ -n "$spec" ]; then
    cargo update -p "$spec" --precise "$want"
    echo "  pinned $spec -> $want"
  else
    echo "  !! could not pin $name to $want" >&2
  fi
}

echo "pinning dependencies to edition-2021 versions..."
pin blake3               1.8.0     # 1.8.7 pulls digest 0.11 -> block-buffer 0.12 (edition 2024)
pin zeroize              1.8.1
pin proc-macro-crate     3.4.0     # 3.5.0 pulls toml_edit 0.25 (edition 2024)
pin indexmap             2.11.4    # 2.14 + its hashbrown are edition 2024
pin toml_parser          1.0.6
pin unicode-segmentation 1.12.0    # 1.13 declares rust-version 1.85

echo
echo "done. now run: anchor build"
