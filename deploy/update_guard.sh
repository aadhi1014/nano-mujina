#!/bin/sh
# Automatic rollback for a firmware update that doesn't come up.
#
# The firmware update API (POST /api/v0/firmware/{target} and
# /api/v0/firmware/bundle, mujina-miner/src/api/v0.rs) keeps each replaced
# binary as "<path>.prev" (the last known-good copy), swaps the new one in,
# writes UPDATE_PENDING listing what it replaced, and reboots. This script
# runs once per boot, first thing from mujina_display_startup.sh:
#
#   - no UPDATE_PENDING: nothing to do (normal boot).
#   - UPDATE_PENDING present: wait up to GUARD_TIMEOUT_S for the miner to be
#     healthy -- rtos_core (big core) and mujina-minerd (Linux) talking over
#     IPC with the chain enumerated (/nano3s-detail: ipc_connected true and
#     asics_total > 0), HEALTHY_STREAK checks in a row. Healthy -> clear
#     UPDATE_PENDING (the .prev copies stay as the rollback point for next
#     time). Not healthy in time -> restore every listed .prev, keep the bad
#     binary as "<path>.failed", clear UPDATE_PENDING, reboot.
#   - A second boot that still finds UPDATE_PENDING with boots >= 1 means the
#     previous boot never confirmed (hung, crashed, or was power-cycled
#     mid-check): roll back immediately rather than wait again.
#
# Failure this was written for (2026-12-02): an rtos_core.elf built with the
# wrong RT-Smart toolchain never starts on the big core, mujina-minerd blocks
# forever in "connecting to rtos_core", and the dashboard sits at "starting"
# until someone restores the old binary over SSH.

PENDING=/data/update_pending
LOG=/data/update_guard.log
HEALTH_URL=http://127.0.0.1/nano3s-detail
GUARD_TIMEOUT_S=300
POLL_S=10
HEALTHY_STREAK=3

log() {
    echo "$(date '+%F %T') $*" >> "$LOG"
}

[ -f "$PENDING" ] || exit 0

# UPDATE_PENDING format: "boots=N" line, then one live path per line.
boots=$(sed -n 's/^boots=//p' "$PENDING")
boots=${boots:-0}
files=$(grep -v '^boots=' "$PENDING")

rollback() {
    log "ROLLBACK ($1)"
    for f in $files; do
        if [ -f "$f.prev" ]; then
            [ -f "$f" ] && mv -f "$f" "$f.failed"
            cp -f "$f.prev" "$f" && chmod 755 "$f"
            log "  restored $f from $f.prev (bad copy kept as $f.failed)"
        else
            log "  no $f.prev -- left $f as is"
        fi
    done
    rm -f "$PENDING"
    sync
    log "rebooting into the previous firmware"
    reboot
    exit 0
}

if [ "$boots" -ge 1 ]; then
    rollback "boot $((boots + 1)) after the update and it was never confirmed healthy"
fi

# Record this boot before waiting, so a hang/crash mid-check is caught by
# the next boot's "boots >= 1" check above.
{ echo "boots=$((boots + 1))"; echo "$files"; } > "$PENDING.tmp" && mv -f "$PENDING.tmp" "$PENDING"
sync
log "update pending for: $(echo $files) -- waiting up to ${GUARD_TIMEOUT_S}s for a healthy miner"

elapsed=0
streak=0
while [ "$elapsed" -lt "$GUARD_TIMEOUT_S" ]; do
    body=$(wget -q -T 5 -O - "$HEALTH_URL" 2>/dev/null)
    if echo "$body" | grep -q '"ipc_connected":true' \
        && ! echo "$body" | grep -q '"asics_total":0[,}]' \
        && echo "$body" | grep -q '"asics_total":'; then
        streak=$((streak + 1))
        if [ "$streak" -ge "$HEALTHY_STREAK" ]; then
            rm -f "$PENDING"
            sync
            log "update confirmed healthy after ${elapsed}s"
            exit 0
        fi
    else
        streak=0
    fi
    sleep "$POLL_S"
    elapsed=$((elapsed + POLL_S))
done

rollback "no healthy status within ${GUARD_TIMEOUT_S}s"
