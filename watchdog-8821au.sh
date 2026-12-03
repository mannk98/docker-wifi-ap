#!/bin/bash

#===============================================================================
# Script: RTL8821AU SurpriseRemoved Auto-Heal Watchdog
# Description: Watches live kernel logs (dmesg -W) for RTL8821AU driver lockups
#              ("SurpriseRemoved(True)" / "rtw_cmd_thread ... break") and
#              automatically recovers the USB dongle via modprobe + usbreset
#              without needing to physically unplug the dongle.
#===============================================================================

set -u

USB_ID="${USB_ID:-2357:011f}"
DRIVER_MODULE="${DRIVER_MODULE:-8821au}"
CONTAINER_NAME="${CONTAINER_NAME:-wifi-ap}"
COOLDOWN_SEC="${COOLDOWN_SEC:-60}"

LAST_RECOVER=0

log() {
    echo "[$(date '+%Y-%m-%d %H:%M:%S')] [wifi-ap-watchdog] $*"
}

recover_dongle() {
    local now
    now=$(date +%s)
    local elapsed=$((now - LAST_RECOVER))

    if [ "$elapsed" -lt "$COOLDOWN_SEC" ]; then
        log "Skipping recovery (within ${COOLDOWN_SEC}s cooldown, ${elapsed}s elapsed)"
        return 0
    fi

    # Wait briefly to distinguish a real USB disconnect from a SurpriseRemoved zombie lockup
    sleep 2

    if ! lsusb -d "$USB_ID" >/dev/null 2>&1; then
        log "WARN: USB device $USB_ID is not attached to this host/VM (real USB disconnect); skipping soft-reset."
        return 0
    fi

    LAST_RECOVER=$(date +%s)
    log "Detected $DRIVER_MODULE lockup while USB $USB_ID is still attached. Starting auto-recovery..."

    log "Step 1/5: Stopping container '$CONTAINER_NAME'..."
    docker stop "$CONTAINER_NAME" >/dev/null 2>&1 || true

    log "Step 2/5: Unloading kernel module '$DRIVER_MODULE'..."
    /usr/sbin/modprobe -r "$DRIVER_MODULE" 2>/dev/null || modprobe -r "$DRIVER_MODULE" 2>/dev/null || true
    sleep 1

    log "Step 3/5: Soft-resetting USB device $USB_ID..."
    if command -v usbreset >/dev/null 2>&1; then
        usbreset "$USB_ID" || log "WARN: usbreset returned non-zero"
    else
        log "WARN: usbreset not found; relying on module reload only"
    fi
    sleep 2

    log "Step 4/5: Reloading kernel module '$DRIVER_MODULE'..."
    /usr/sbin/modprobe "$DRIVER_MODULE" 2>/dev/null || modprobe "$DRIVER_MODULE" 2>/dev/null || true
    sleep 2

    log "Step 5/5: Starting container '$CONTAINER_NAME'..."
    docker start "$CONTAINER_NAME" >/dev/null 2>&1 || log "ERROR: failed to start container '$CONTAINER_NAME'"

    # Refresh timestamp after recovery finishes so recovery logs don't re-trigger immediately
    LAST_RECOVER=$(date +%s)
    log "Auto-recovery sequence completed."
}

main() {
    if [ "$EUID" -ne 0 ]; then
        echo "This watchdog must run as root." >&2
        exit 1
    fi

    log "Watchdog started (USB_ID=$USB_ID, DRIVER=$DRIVER_MODULE, CONTAINER=$CONTAINER_NAME, COOLDOWN=${COOLDOWN_SEC}s)"
    log "Monitoring live kernel log (dmesg -W) for SurpriseRemoved lockups..."

    # -W (--follow-new) only reads new kernel messages from this point onward
    dmesg -W 2>/dev/null | while IFS= read -r line; do
        if [[ "$line" == *"SurpriseRemoved(True)"* ]] || [[ "$line" == *"rtw_cmd_thread:"*"break"* ]]; then
            log "Trigger matched: $line"
            recover_dongle
        fi
    done
}

main "$@"

