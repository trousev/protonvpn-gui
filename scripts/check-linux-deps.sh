#!/usr/bin/env bash
#
# Fails if the Linux build graph picks up a crate that exists only for another operating system.
#
# This is a Linux-only tool. The window is a Wayland/X11 window, the tray speaks
# StatusNotifierItem over the session bus, and the only program the app ever executes is the
# `protonvpn` CLI. Android, Windows and macOS are not supported and are not built.
#
# Cargo still *resolves* the cross-platform branches of `winit`, `softbuffer`, `zbus` and `tokio`:
# `Cargo.lock` is a union over every target, and nothing can tell a dependency to forget its
# `[target.'cfg(windows)'.dependencies]` table. That is a property of the ecosystem, not a bug we
# can fix here, so the lock file is allowed to mention them. What this script guarantees is the
# thing that actually matters: none of them is ever compiled on Linux.
#
# The crate count is ratcheted. A wrapper around a CLI that grows its dependency graph by
# accident is how this one reached two hundred crates, so growth has to be a deliberate edit to
# `MAX_CRATES` rather than a side effect of someone's feature flag.
#
# Usage: scripts/check-linux-deps.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# The Linux closure: 216 as of the ksni 0.3.7 group bump, which also took serde_json 1.0.154 and
# sha2 0.11.1 and moved nothing. Only `ksni` grew the graph: a patch release that made `arc-swap`
# and `crossbeam-queue` unconditional dependencies, `arc-swap` bringing `rustversion`, which the
# lock already held for another platform and no Linux build compiled before. None of the three is
# reachable from our code; they are the price of the tray crate staying current instead of being
# pinned below a patch release over a number. No feature of ours arrived with them — this is a
# decision to keep the dependency fresh, not a gain, and it is recorded as one.
# Before that: 213 as of sha2 0.11, a dependabot bump from 0.10.9. The major version moved the
# crate onto `digest` 0.11, which retired `generic-array` — nowhere else in the graph — and brought
# `hybrid-array` and `const-oid` in its place: two crates where there was one, which is the
# whole of the growth. Nothing of ours moved with it; `sha256_file` reads the same against the new
# `Digest`. The bump is taken rather than deferred because this is the crate that decides whether a
# downloaded AppImage is the file we meant to download, and 0.11 is a stable release whose MSRV of
# 1.85 sits below our 1.88.
# Before that: 212 as of the localization. Project Fluent added 10 — `fluent-bundle`
# with `fluent-syntax`, `fluent-langneg`, `intl-memoizer`, `intl_pluralrules`, `unic-langid` and its
# `-impl`, `type-map`, `self_cell` and `smallvec`; `rustc-hash` and `memchr` were already here.
# The catalogue is not something to hand-roll: a language needs plural rules (`ru` has three forms
# where `en` has two), and context has to live beside the string rather than in a comment three
# files away. `build.rs` then makes an incomplete translation a compile error.
# Before that: 202 as of the AppImage updater. That feature added 7 — `sha2` with
# `digest`, `block-buffer`, `crypto-common`, `generic-array`, `typenum` and `cpufeatures` — because
# the updater checks a downloaded image against the `SHA256SUMS` published with it, and a hash is the
# wrong thing to hand-roll: a subtly wrong implementation fails silently, and this check is what the
# whole update path rests on. RustCrypto's crate, default features, nothing else pulled in.
# Before that: 195 after the iced 0.14 upgrade, which dropped 29 crates — among them `png` with
# `flate2`/`miniz_oxide`, `palette`, `rayon` and the `drm` family — and added 6 (`harfrust`,
# `core_maths`, `iced_debug`, `iced_program`, `lilt`, `linebender_resource_handle`). Raise this only
# with the reason in the commit message.
#
# The ceiling is 300 by the maintainer's request: headroom, not a measurement. The block above is
# the measured 216, printed on every run, and the foreign-platform check is untouched. What changed
# is that the count no longer fails below 300, so up to 84 crates can arrive through a dependabot
# group without anyone editing this number — the trade asked for, since a group that adds a few
# crates should not need a hand edit before it can merge. The cost is that the ratchet stops being
# a trigger and becomes a report; lower this back toward the measurement when that is worth more
# than the churn.
MAX_CRATES=300

HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
if [[ -z "$HOST_TRIPLE" ]]; then
    echo 'error: could not determine the host triple from `rustc -vV`' >&2
    exit 1
fi

# `--locked`: the graph we check has to be the graph we ship. Without it this would happily
# resolve a fresh lock file and measure something no build will ever use.
graph="$(cargo tree --workspace --edges normal,build --target "$HOST_TRIPLE" \
    --prefix none --locked 2>/dev/null \
    | sed -E 's/ v[0-9].*$//; s/ \([*]\)$//' \
    | grep -v '^$' \
    | sort -u)"

foreign="$(grep -E '^(windows|winapi|objc|core-foundation|core-graphics|dispatch|android|ndk|jni|wasm|web-sys|js-sys|redox|hermit|fuchsia|wasi)' <<<"$graph" || true)"

if [[ -n "$foreign" ]]; then
    echo "error: the Linux build would compile crates for another operating system:" >&2
    sed 's/^/  /' <<<"$foreign" >&2
    echo >&2
    echo 'This project is Linux only; find what pulled them in with `cargo tree -i <crate>`.' >&2
    exit 1
fi

count="$(wc -l <<<"$graph")"
echo "$count crates in the Linux build graph (ceiling $MAX_CRATES), none for another platform"

if ((count > MAX_CRATES)); then
    echo "error: the graph grew by $((count - MAX_CRATES)) crate(s)." >&2
    echo 'Adding a dependency is a decision: explain it, then raise MAX_CRATES in this script.' >&2
    exit 1
fi
