# Docker WiFi Access Point (`docker-wifi-ap`)

A plug-and-play **Dockerized WiFi Access Point (`hostapd` + `dnsmasq` + `iptables` NAT)** for Linux. It automatically detects USB WiFi dongles, selects optimal 5GHz/2.4GHz bands and channels, and manages NAT/routing rules without disrupting existing Docker `iptables` chains on the host.

---

## Key Features

- **Auto-detect Interfaces:** Automatically identifies your USB WiFi interface (`wlx*` / `wlan*`) and the outbound internet interface (`ETH_IFACE`) when set to `auto`.
- **Auto-detect Band & Channel:** Queries hardware capabilities (`iw phy`) to prioritize **5GHz (802.11ac/n)** when supported, or falls back to **2.4GHz (802.11n/g)** on non-overlapping channels (`1`, `6`, `11`).
- **Docker-safe `iptables`:** Inserts only AP-specific NAT/FORWARD rules and cleanly removes them on `docker stop`, avoiding `iptables -F` which would break other Docker containers.
- **No Host DNS Conflicts:** Configures `dnsmasq` to bind strictly to the AP gateway IP, avoiding port `53` conflicts with `systemd-resolved` on Ubuntu/Debian hosts.
- **Self-healing & Auto-restart:** Configured with `restart: unless-stopped` and a built-in process monitor to recover automatically across host reboots or USB dongle reconnects.
- **Built-in Web Monitor & CLI (`ap-clients`):** Real-time Web Dashboard (default port `8050`) and terminal CLI showing connected devices, RSSI signal bars, live Upload/Download speeds, and exact per-device traffic usage via `iptables` accounting.

---

## Supported Hardware (USB WiFi Dongles)

The Docker container works with **any Linux `nl80211`-compatible WiFi adapter** that supports **AP (Master) mode** (`iw list | grep -A 10 "Supported interface modes"`).

### Tested & Verified Dongles

| Device Model | USB ID (`lsusb`) | Chipset | Linux Driver Module | Band Support |
| :--- | :--- | :--- | :--- | :--- |
| **TP-Link Archer T3U / T2U Series** *(Tested on `man-vm`)* | `2357:011f` | **Realtek RTL8821AU / RTL8811AU** | `8821au` (`rtl8821au` DKMS) | Dual-Band (2.4GHz & 5GHz 802.11ac) |
| **TP-Link Archer T3U / T3U Plus / T3U Nano (AC1300)** | `2357:012d` / `2357:0138` | **Realtek RTL8812BU / RTL8822BU** | `rtw88_8822bu` (Kernel 6.2+) / `88x2bu` | Dual-Band (2.4GHz & 5GHz 802.11ac) |
| **Other `nl80211` USB Adapters** | Various | MediaTek (`mt76x2u`, `mt7921u`), Ralink (`rt2800usb`), Atheros (`ath9k_htc`) | In-kernel Linux drivers | 2.4GHz / 5GHz |

> **Note on `man-vm` Hardware Check:**
> Output from `lsusb` and `dmesg` on `man-vm` identifies the connected dongle as:
> - **USB ID:** `2357:011f` (`TP-Link 802.11ac WLAN Adapter`)
> - **Chipset / Driver:** **Realtek RTL8821AU / RTL8811AU** (`rtl8821au` / `8821au` out-of-tree DKMS module `v5.12.5.2`)

---

## Quick Start

### Step 1: Install the USB WiFi Driver on the Host (One-time setup)

If your Linux host does not automatically create a `wlx...` interface when plugging in the dongle (common with **Realtek RTL8821AU / RTL8811AU** `2357:011f`), run the included helper script on your host to install the DKMS driver (`morrownr/8821au-20210708`) and configure `NetworkManager` to ignore `wlx*` interfaces:

```bash
chmod +x install-driver.sh
sudo ./install-driver.sh
```

*(If `ip link` on your host already shows your `wlx...` or `wlan...` interface, you can skip this step).*

### Step 2: Configure WiFi Credentials (Optional)

Create a `.env` file from `.env.example` to customize your `WIFI_SSID` and `WIFI_PASSWORD`:

```bash
cp .env.example .env
nano .env
```

### Step 3: Start the Access Point

```bash
docker compose up -d --build
```

> **Note:** If `docker build` fails to resolve DNS due to broken bridge NAT on the host, build the image using host networking first:
> ```bash
> docker build --network=host -t wifi-ap-container:latest .
> docker compose up -d
> ```

---

## Configuration (`.env`)

| Variable | Default | Description |
| :--- | :--- | :--- |
| `WIFI_IFACE` | `auto` | Wireless interface for the AP (`auto` prioritizes USB WiFi `wlx*` interfaces) |
| `ETH_IFACE` | `auto` | Outbound internet interface for NAT (`auto` detects via `default route`) |
| `WIFI_SSID` | `matinhieu` | WiFi network name (SSID) |
| `WIFI_PASSWORD` | `88888888` | WiFi WPA2-PSK passphrase (minimum 8 characters) |
| `WIFI_HIDDEN` | `0` | `0`: Broadcast SSID, `1`: Hide SSID |
| `WIFI_BAND` | `auto` | `auto` (prefers 5GHz), `5ghz`, or `2.4ghz` |
| `WIFI_CHANNEL` | `auto` | `auto` or a specific channel number (e.g., `6` for 2.4GHz, `36`/`149` for 5GHz) |
| `COUNTRY_CODE` | `US` | Regulatory domain country code (`US`, `VN`, `TW`, `JP`, etc.) |
| `AP_IP` | `192.168.50.1` | Access Point gateway IP address |
| `AP_SUBNET` | `192.168.50.0/24` | Access Point subnet CIDR |
| `DHCP_START` | `192.168.50.10` | DHCP pool start address |
| `DHCP_END` | `192.168.50.100` | DHCP pool end address |
| `DHCP_LEASE` | `12h` | DHCP lease duration |
| `DASHBOARD_ENABLED` | `1` | Enable (`1`) or disable (`0`) the built-in Web Monitor Dashboard |
| `DASHBOARD_BIND` | `0.0.0.0` | Listen address for Web Dashboard (`0.0.0.0` or specific host IP) |
| `DASHBOARD_PORT` | `8050` | HTTP port for Web Dashboard (`http://<host-ip>:8050`) |
| `DASHBOARD_PASSWORD` | *(empty)* | Password to protect the Web Dashboard via `/login` (`HttpOnly` session cookie); empty disables auth |

---

## Useful Commands

- **Open Web Monitor Dashboard (connected devices, signal, live speed & per-device usage):**
  Open `http://<host-ip>:8050` in your browser (JSON API at `/api/stats`).
- **View connected devices & per-device traffic in terminal (CLI):**
  ```bash
  docker exec wifi-ap ap-clients
  # Online devices only:
  docker exec wifi-ap ap-clients --online
  ```
- **View Access Point logs:**
  ```bash
  docker compose logs -f
  ```
- **Check wireless interface status, channel, and `txpower`:**
  ```bash
  docker exec wifi-ap iw dev
  ```
- **List connected DHCP clients (IP, MAC, Hostname):**
  ```bash
  docker exec wifi-ap cat /var/lib/misc/dnsmasq.leases
  ```
- **Inspect connected station signal strength (RSSI, TX/RX bitrates):**
  ```bash
  docker exec wifi-ap sh -c 'iw dev $(iw dev | awk "\$1==\"Interface\"{print \$2; exit}") station dump'
  ```
- **Stop the Access Point (automatically brings down the interface and cleans up `iptables` rules):**
  ```bash
  docker compose down
  ```

---

## Troubleshooting

### Dongle LED stays solid (stops blinking) and WiFi drops after a few days

With Realtek `RTL8821AU` USB dongles running 24/7 in AP mode (especially over VM USB passthrough), the chip firmware or USB bus can occasionally stall due to power saving (`rtw_power_mgnt`, USB autosuspend), USB URB timeouts, or thermal lockup. Because `hostapd` does not always crash when this happens, the container may still appear `Up`.

#### 1. Debug commands (run **before** unplugging the USB dongle)

```bash
# 1. Check kernel / USB / driver errors (look for status=-110, -71, -32, or USB resets)
sudo dmesg -T | grep -iE "8821|rtl|usb|xhci|wlx|error|timeout|reset" | tail -n 50

# 2. Check current 8821au driver power-saving parameters
grep -H . /sys/module/8821au/parameters/rtw_power_mgnt \
          /sys/module/8821au/parameters/rtw_enusbss \
          /sys/module/8821au/parameters/rtw_ips_mode \
          /sys/module/8821au/parameters/rtw_switch_usb_mode 2>/dev/null

# 3. Check USB autosuspend state for TP-Link (2357:011f)
for d in /sys/bus/usb/devices/*; do
  if [ -f "$d/idVendor" ] && grep -q "2357" "$d/idVendor"; then
    echo "Device: $d | control=$(cat $d/power/control) | runtime_status=$(cat $d/power/runtime_status)"
  fi
done

# 4. Check container logs and AP interface status
docker compose logs --tail=80
docker exec wifi-ap iw dev
```

#### 2. Recommended host-side fix (disable WiFi Power Saving & USB Autosuspend)

Disable `8821au` driver power management on the Linux host:

```bash
sudo tee /etc/modprobe.d/8821au.conf <<EOF
options 8821au rtw_power_mgnt=0 rtw_enusbss=0 rtw_ips_mode=0 rtw_drv_log_level=1
EOF
```

Prevent Linux from auto-suspending the USB WiFi dongle (`2357:011f`):

```bash
sudo tee /etc/udev/rules.d/50-usb-wifi-no-suspend.rules <<EOF
ACTION=="add", SUBSYSTEM=="usb", ATTR{idVendor}=="2357", ATTR{idProduct}=="011f", TEST=="power/control", ATTR{power/control}="on"
EOF
sudo udevadm control --reload-rules
```

Then reload the `8821au` module (or reboot the host) and restart the container.

#### 3. Auto-Heal Watchdog for `SurpriseRemoved(True)` lockups (VM USB passthrough)

When running `8821au` over VM USB passthrough (QEMU/UTM), transient USB errors can cause the driver to log `RTW: rtw_cmd_thread: DriverStopped(False) SurpriseRemoved(True)` while the USB dongle remains attached in a zombie state. You can install the included lightweight `systemd` watchdog to automatically recover the dongle (`modprobe -r` → `usbreset` → `modprobe` → `docker start`) within ~12 seconds:

```bash
chmod +x watchdog-8821au.sh install-watchdog.sh
sudo ./install-watchdog.sh

# View watchdog logs
journalctl -u wifi-ap-watchdog -f
```

---

## License

This project is licensed under the [Apache License 2.0](LICENSE).
