#!/usr/bin/env bash
# The follower lane on the lazyfs power-off rig (ADR-1008, dispatch-only):
# the writer and two `serve --read-only=live` followers (extra processes
# INSIDE the lazyfs container, because a FUSE mount cannot be shared across
# containers) run on one lazyfs store; each crash is the power-off fault
# (clear-cache drops every un-fsynced byte, then docker kill). Unlike
# kill -9, this loses bytes a follower may already have shown, so REL8-4098
# is expected to reproduce here: PIN_KNOWN_DEFECT (default 1) pins it as an
# expected failure, green while a monotonic or phantom violation shows and
# red when none does.
#
# Env: LANE (default everysecond: the mode with a window between a frame's
# write and its sync), TIME_LIMIT (default 120), CHECKPOINT_INTERVAL_SECS
# (default 5), PIN_KNOWN_DEFECT (default 1), JEPSEN_SUFFIX (default
# follow-poweroff). Needs the lazyfs image: `docker build -f
# db-lazyfs.Dockerfile -t relate-jepsen-db-lazyfs:latest .` (run-poweroff.sh
# does it) and a FUSE-capable docker host; exit 77 = no /dev/fuse (skipped).
set -euo pipefail
cd "$(dirname "$0")"

JEPSEN_SUFFIX="${JEPSEN_SUFFIX:-follow-poweroff}"
. ./lib/isolation.sh
LANE="${LANE:-everysecond}"
TIME_LIMIT="${TIME_LIMIT:-120}"
CHECKPOINT_INTERVAL_SECS="${CHECKPOINT_INTERVAL_SECS:-5}"
PIN_KNOWN_DEFECT="${PIN_KNOWN_DEFECT:-1}"
COMPOSE=(docker compose -f docker-compose.yml -f docker-compose.lazyfs.yml)

if ! docker run --rm --privileged --device /dev/fuse ubuntu:26.04 \
        sh -c 'test -c /dev/fuse' >/dev/null 2>&1; then
  echo "SKIP: no /dev/fuse reachable in docker containers on this host. Nothing ran." >&2
  exit 77
fi
docker image inspect relate-jepsen-db-lazyfs:latest >/dev/null 2>&1 || {
  echo "error: relate-jepsen-db-lazyfs:latest is missing (build it with db-lazyfs.Dockerfile)" >&2
  exit 1
}

export RELATE_DURABILITY_MODE="$LANE"
export RELATE_CHECKPOINT_INTERVAL_SECS="$CHECKPOINT_INTERVAL_SECS"
"${COMPOSE[@]}" build control
"${COMPOSE[@]}" up -d --force-recreate db

mkdir -p runs
RUN_LOG="runs/$(date -u +%Y%m%dT%H%M%SZ)-follow-poweroff.log"
flags=(--workload follow --follow-rig lazyfs --nemesis mid-checkpoint
       --lane "$LANE" --checkpoint-interval-secs "$CHECKPOINT_INTERVAL_SECS"
       --db-container "$DB_CONTAINER" --data-volume "$DATA_VOLUME"
       --time-limit "$TIME_LIMIT")
[ "$PIN_KNOWN_DEFECT" = 1 ] || flags+=(--no-pin-known-defect)
set +e
timeout 1800 "${COMPOSE[@]}" run --rm control clojure -M:run test "${flags[@]}" "$@" 2>&1 | tee "$RUN_LOG"
STATUS="${PIPESTATUS[0]}"
set -e
"${COMPOSE[@]}" down
echo "run log: $RUN_LOG"
exit "$STATUS"
