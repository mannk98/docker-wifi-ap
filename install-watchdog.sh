#!/bin/bash

#===============================================================================
# Script: Install wifi-ap-watchdog systemd service
# Description: Installs watchdog-8821au.sh as a lightweight systemd service
#              that auto-recovers RTL8821AU SurpriseRemoved(True) lockups.
#===============================================================================

set -e

if [ "$EUID" -ne 0 ]; then
    echo "Please run as root: sudo $0" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_BIN="/usr/local/bin/wifi-ap-watchdog.sh"
SERVICE_FILE="/etc/systemd/system/wifi-ap-watchdog.service"

# Ensure usbreset is available (part of usbutils on Debian/Ubuntu)
if ! command -v usbreset >/dev/null 2>&1; then
    apt-get update -qq && apt-get install -y -qq usbutils
fi

install -m 755 "$SCRIPT_DIR/watchdog-8821au.sh" "$INSTALL_BIN"

cat > "$SERVICE_FILE" << 'EOF'
[Unit]
Description=RTL8821AU WiFi AP Auto-Heal Watchdog (SurpriseRemoved recovery)
After=network-online.target docker.service
Wants=docker.service

[Service]
Type=simple
ExecStart=/usr/local/bin/wifi-ap-watchdog.sh
Environment=USB_ID=2357:011f
Environment=DRIVER_MODULE=8821au
Environment=CONTAINER_NAME=wifi-ap
Environment=COOLDOWN_SEC=60
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now wifi-ap-watchdog.service
systemctl status wifi-ap-watchdog.service --no-pager

