#!/bin/sh
# Run any command (default: scripts/check.sh) in the public check image.
#   docker build -f scripts/Dockerfile.check -t sessionsation-public-check:local scripts
#   scripts/docker-check.sh [scripts/check.sh --quick]
# /tmp is a tmpfs: the tests create thousands of fsynced files, which on a spinning
# or network-backed disk dominate the run time. Override CHECK_TARGET (build tree)
# and CHECK_REGISTRY (cargo registry cache) to reuse caches between runs.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
target="${CHECK_TARGET:-$root/target-docker}"
mkdir -p "$target"
[ "$#" -gt 0 ] || set -- scripts/check.sh
# Hull (.hull/map.toml) runs on the host first (the image has no Node). Like CI it
# scores commits: HEAD merged onto HULL_BASE (default: the upstream branch, else main).
# Its pinned dependencies are installed once into .hull (ignored); missing ones fail.
hull="$root/.hull"
shfmt="${HULL_SHFMT:-$hull/shfmt}"
if ! command -v node >/dev/null 2>&1 || [ ! -d "$hull/node_modules" ] || [ ! -x "$shfmt" ]; then
    packages=$(sed -n 's/.*--ignore-scripts \(marked@.*\)$/\1/p' "$root/.github/workflows/hull.yml")
    echo "docker-check: Hull needs node 22+, .hull/node_modules and shfmt v3.12.0 ($shfmt):" >&2
    echo "  npm install --prefix .hull --no-save --package-lock=false --ignore-scripts $packages" >&2
    echo "  curl -fsSL -o .hull/shfmt https://github.com/mvdan/sh/releases/download/v3.12.0/shfmt_v3.12.0_linux_amd64 && chmod +x .hull/shfmt" >&2
    exit 1
fi
base="${HULL_BASE:-$(git -C "$root" rev-parse --abbrev-ref '@{upstream}' 2>/dev/null || echo main)}"
[ -z "$(git -C "$root" status --porcelain)" ] ||
    echo "docker-check: Hull scores HEAD; uncommitted changes are not scored" >&2
if ! receipt=$(HULL_SHFMT="$shfmt" node "$hull/hull.mjs" check --base "$base" --root "$root"); then
    printf '%s\n' "$receipt" >&2
    echo "docker-check: Hull check against $base failed" >&2
    exit 1
fi
echo "docker-check: Hull check against $base passed" >&2
registry=
[ -z "${CHECK_REGISTRY:-}" ] || registry="-v $CHECK_REGISTRY:/usr/local/cargo/registry"
# SYS_RESOURCE: the hook-pipe test hangs once root's pipe pages pass the kernel soft limit.
# shellcheck disable=SC2086
exec docker run --rm --cap-add SYS_RESOURCE -v "$root:/work" -w /work -e CARGO_TARGET_DIR=/target \
    -e RUST_TEST_THREADS -e TOKIO_WORKER_THREADS -e SESSIONSATION_TEST_TIME_SCALE \
    -e SESSIONSATION_NO_NEXTEST -e NEXTEST_TEST_THREADS -e SESSIONSATION_RELEASE_STEP \
    -v "$target:/target" $registry --tmpfs /tmp:rw,exec,size="${CHECK_TMPFS:-6g}" \
    "${CHECK_IMAGE:-sessionsation-public-check:local}" "$@"
