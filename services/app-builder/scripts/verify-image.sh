#!/usr/bin/env bash
set -euo pipefail
image=${1:?Usage: verify-image.sh BUILDER_IMAGE}
# The outer process runs without capabilities; the worker creates its own user namespace.
sandbox=(--cap-drop ALL --read-only --tmpfs /tmp:rw,mode=1777,size=1g
  --tmpfs /work:rw,exec,nosuid,nodev,mode=1777,size=1g -e TMPDIR=/work
  --security-opt no-new-privileges --security-opt apparmor=rootcx-builder-ci
  --security-opt "seccomp=$PWD/docker/builder-test-seccomp.json" --security-opt systempaths=unconfined)
# No source mount: exercise exactly the files shipped in the candidate image.
docker run --rm --network none \
  "${sandbox[@]}" \
  --entrypoint node "$image" --test \
  test/engine.test.mjs test/provider-proxy.test.mjs \
  test/opencode.integration.test.mjs test/sdk.test.mjs test/sandbox.test.mjs \
  test/network-sandbox.test.mjs test/backup.test.mjs test/startup.test.mjs test/tls.test.mjs \
  test/plan.test.mjs test/narrator.test.mjs test/narration-context.test.mjs
# Qualify dependency installation separately; only the public registry is allowed
# from the sandbox even though this disposable container has external networking.
docker run --rm \
  "${sandbox[@]}" \
  -e ROOTCX_SANDBOX_NETWORK_TESTS=true --entrypoint node "$image" \
  --test --test-name-pattern='npm and Bun download|installed frontend is rebuilt|publication checks report' test/network-sandbox.test.mjs test/sandbox.test.mjs
