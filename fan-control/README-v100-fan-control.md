# V100 Fan Control — MSI MAG X870E TOMAHAWK WIFI

Controls the external blower on **physical SYS_FAN4** based on actual NVIDIA V100 GPU temperature.
All other fan channels (CPU, AIO pump, case fans) are left completely alone.

---

## Hardware

| Component | Detail |
|---|---|
| Motherboard | MSI MAG X870E TOMAHAWK WIFI (MS-7E59) |
| EC/Super-I/O | Nuvoton NCT6687DR |
| GPU | NVIDIA Tesla PG500-216 / V100 32 GB PCIe |
| Blower | Connected to physical **SYS_FAN4** header |
| BIOS fan mode | DC (as configured in MSI BIOS) |
| BIOS idle RPM | ~4700 RPM |

---

## Linux PWM Mapping

**The physical SYS_FAN4 label on the board does NOT necessarily equal Linux `pwm4`.**
The nct6687 driver uses MSI's alternative fan register layout when `msi_fan_brute_force=1`.

Fill this in after running `discover-fan-channel.sh`:

| Physical header | Linux channel | hwmon path |
|---|---|---|
| SYS_FAN4 | `pwm5` / `fan5_input` | nct6687 under `/sys/class/hwmon/hwmon*/` |

---

## Fan Curve

| GPU Temp | Controller value (0–255) |
|---|---:|
| ≤ 34 °C | 127 |
| 40 °C | 153 |
| 50 °C | 178 |
| 58 °C | 210 |
| 65 °C | 235 |
| ≥ 70 °C | 255 |

The 2026-11-05 idle setting lowers only the curve below 40 °C. Values at 40 °C
and above remain at the previously deployed settings. The minimum controller
value is 127, the lowest setting verified live by tach; the daemon starts at 255 and ramps down gradually. The
motherboard is configured for DC mode, so the Linux `pwm5` value controls
that header's output even though the electrical fan mode is DC.

- Linear interpolation between breakpoints
- Ramp-up: immediate
- Ramp-down: max 5 controller units per 2-second cycle
- Force 100% at ≥ 75 °C
- CRITICAL log at ≥ 80 °C
- Force 100% if nvidia-smi fails
- On daemon failure, the 10-second hardware watchdog restores firmware control

---

## 2026-11-05 Quiet Idle Validation

- Before: GPU 34 °C, about 42 W, controller value 145, blower about 2,990–3,020 RPM.
- After: GPU 34 °C, about 42 W, controller value 127, blower 2,659–2,727 RPM (about 11% slower).
- During a 219–221 W workload after the service restart: GPU 59–61 °C,
  blower about 4,000–4,200 RPM. The curve at 40 °C and above did not change.
- `v100-fan-control.service` was active and `fan_control_watchdog` read 10 seconds.
- Original script backup: `/home/bat/v100-fan-control.py.before-quiet-20261105`.
  Restore that file to `/usr/local/sbin/v100-fan-control.py` and restart the
  service to revert the idle curve. No other fan channel was changed.

---

## PWM Calibration Table

Fill in after running Phase 4 of `discover-fan-channel.sh`:

| PWM | Duty % | Blower RPM | GPU Temp | Notes |
|---|---|---|---|---|
| 255 | 100% | | | |
| 204 | 80%  | | | |
| 178 | 70%  | | | |
| 153 | 60%  | | | |

---

## Watchdog

When the nct6687 driver is loaded with `msi_fan_brute_force=1`, it exposes
`/sys/class/hwmon/hwmonN/fan_control_watchdog`.

The daemon:
1. Arms the watchdog for 10 seconds on startup
2. Refreshes it every ~3 seconds while running
3. On clean shutdown (SIGTERM/SIGINT): restores `pwmN_enable=2`, then writes 0 to disarm

If the daemon crashes or is killed hard, the 10-second watchdog expires and the driver
restores the firmware fan curve automatically. **No manual intervention needed.**

---

## Setup Procedure

### 1. Install nct6687d driver (if not already installed)

```bash
sudo apt install dkms build-essential linux-headers-$(uname -r)
git clone https://github.com/Fred78290/nct6687d
cd nct6687d
sudo make dkms-install
```

### 2. Configure module options

```bash
echo 'blacklist nct6683' | sudo tee /etc/modprobe.d/nct6683-blacklist.conf
echo 'options nct6687 msi_fan_brute_force=1' | sudo tee /etc/modprobe.d/nct6687.conf
sudo modprobe -r nct6683 2>/dev/null; sudo modprobe nct6687 msi_fan_brute_force=1
```

Verify:
```bash
dmesg | grep -i 'msi\|nct668\|nuvoton'
# Expect: "Detected MSI board; using alternative fan configuration (msi_alt1)"
```

### 3. Discover the correct PWM channel

```bash
sudo bash discover-fan-channel.sh
```

Follow the interactive prompts. The script will:
- Identify which `fanN_input` reads ~4700 RPM (the V100 blower)
- Briefly bump each candidate channel to confirm physical response
- Output the exact config values to use

### 4. Fill in the config

```bash
sudo cp v100-fan-control.conf.template /etc/v100-fan-control.conf
sudo nano /etc/v100-fan-control.conf
```

Set `gpu_uuid` and `pwm_channel` from the discovery output.

### 5. Install

```bash
sudo bash install-v100-fan-control.sh
```

### 6. Foreground test first

```bash
sudo python3 /usr/local/sbin/v100-fan-control.py
```

Watch the log. Run a GPU workload in another terminal:
```bash
watch -n1 'nvidia-smi --query-gpu=temperature.gpu,power.draw,utilization.gpu --format=csv,noheader'
```

Confirm blower speeds up as temperature rises. Press Ctrl-C to stop.
Verify the daemon restores firmware control:
```bash
cat /sys/class/hwmon/hwmonN/pwmX_enable   # should read 2
```

### 7. Test with systemd

```bash
sudo systemctl start v100-fan-control
systemctl status v100-fan-control
journalctl -u v100-fan-control -f
```

### 8. Test watchdog failsafe

```bash
# Note current RPM in firmware auto mode
# Start service, confirm watchdog is active in logs
sudo systemctl start v100-fan-control
# Kill unexpectedly (not stop — that triggers clean shutdown)
sudo kill -9 $(systemctl show -p MainPID --value v100-fan-control)
# Wait ~10 seconds
# Verify blower returns to firmware-controlled speed
cat /sys/class/hwmon/hwmonN/pwmX_enable   # should read 2
```

### 9. Enable at boot (only after all tests pass)

```bash
sudo systemctl enable v100-fan-control
```

---

## Manual Firmware Control Restore

If you need to immediately return to BIOS fan control:

```bash
sudo systemctl stop v100-fan-control
# Replace hwmonN/pwmX with your actual values:
echo 2 | sudo tee /sys/class/hwmon/hwmon*/pwm*_enable
```

Or find the path exactly:
```bash
NCT=$(for d in /sys/class/hwmon/hwmon*; do [ "$(cat $d/name 2>/dev/null)" = "nct6687" ] && echo $d; done)
echo 2 | sudo tee ${NCT}/pwmX_enable   # replace X
```

---

## Complete Uninstall / Revert

```bash
# Stop and disable service
sudo systemctl stop v100-fan-control
sudo systemctl disable v100-fan-control

# Restore firmware fan control manually
NCT=$(for d in /sys/class/hwmon/hwmon*; do [ "$(cat $d/name 2>/dev/null)" = "nct6687" ] && echo $d; done)
for f in ${NCT}/pwm*_enable; do echo 2 | sudo tee "$f"; done

# Remove installed files
sudo rm -f /usr/local/sbin/v100-fan-control.py
sudo rm -f /etc/v100-fan-control.conf
sudo rm -f /etc/systemd/system/v100-fan-control.service
sudo systemctl daemon-reload

# Optionally remove nct6687d driver
# cd nct6687d && sudo make dkms-uninstall
# sudo rm /etc/modprobe.d/nct6683-blacklist.conf
# sudo rm /etc/modprobe.d/nct6687.conf
# sudo modprobe -r nct6687
# sudo modprobe nct6683
```

---

## Troubleshooting After Kernel Updates

The nct6687d DKMS module rebuilds automatically on kernel updates if installed via `make dkms-install`.

If the module fails to load after an update:
```bash
sudo dkms status
sudo dkms autoinstall
# or rebuild manually:
sudo dkms build nct6687/<version> -k $(uname -r)
sudo dkms install nct6687/<version> -k $(uname -r)
```

If hwmon numbering changes (different hwmonN path), the daemon discovers it dynamically — no config change needed.

If `fan_control_watchdog` disappears after a driver update:
- Verify `msi_fan_brute_force=1` is still set in `/etc/modprobe.d/nct6687.conf`
- Reload: `sudo modprobe -r nct6687 && sudo modprobe nct6687 msi_fan_brute_force=1`

---

## Architecture

```
Tesla V100 actual temperature
        │
        │  nvidia-smi every 2 sec (by UUID)
        ▼
v100-fan-control.py
        │  linear interpolation of fan curve
        │  ramp-down limited to 5 PWM/cycle
        │  force 255 on any failure
        ▼
nct6687 hwmon / verified pwmN
        │
        ▼
physical SYS_FAN4 header
        │
        ▼
V100 external blower
```

Watchdog loop (parallel, every 3 s):
```
fan_control_watchdog ← "10" every 3 s
(on crash: expires after 10 s → driver restores firmware curve)
```
