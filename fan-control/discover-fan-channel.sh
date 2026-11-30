#!/bin/bash
# discover-fan-channel.sh
#
# Phase 1–3: Discover which Linux pwmN maps to physical SYS_FAN4 (V100 blower)
# on MSI MAG X870E TOMAHAWK WIFI / MS-7E59.
#
# Run this BEFORE configuring v100-fan-control.py.
# Do NOT use pipefail — inspect output instead.
# Do NOT run as an automated script — follow prompts interactively.

BOLD='\033[1m'
RED='\033[0;31m'
YELLOW='\033[1;33m'
GREEN='\033[0;32m'
RESET='\033[0m'

say()  { printf "${BOLD}>>> %s${RESET}\n" "$*"; }
warn() { printf "${YELLOW}WARN: %s${RESET}\n" "$*"; }
err()  { printf "${RED}ERROR: %s${RESET}\n" "$*"; }
ok()   { printf "${GREEN}OK: %s${RESET}\n" "$*"; }

confirm() {
    printf "${YELLOW}%s [y/N] ${RESET}" "$1"
    read -r ans
    [ "$ans" = "y" ] || [ "$ans" = "Y" ]
}

# ─── PHASE 1: SYSTEM INSPECTION ──────────────────────────────────────────────

say "PHASE 1 — System inspection"
echo ""

echo "=== Kernel / board ==="
uname -a
echo ""
printf "Board name:   "; cat /sys/class/dmi/id/board_name   2>/dev/null || echo "(not readable)"
printf "Board vendor: "; cat /sys/class/dmi/id/board_vendor 2>/dev/null || echo "(not readable)"
printf "Product name: "; cat /sys/class/dmi/id/product_name 2>/dev/null || echo "(not readable)"
echo ""

BOARD=$(cat /sys/class/dmi/id/board_name 2>/dev/null)
if [ "$BOARD" != "MS-7E59" ]; then
    warn "Board name is '$BOARD', expected 'MS-7E59'. Proceed with caution."
else
    ok "Board confirmed: MS-7E59"
fi
echo ""

echo "=== nvidia-smi ==="
if ! command -v nvidia-smi > /dev/null 2>&1; then
    err "nvidia-smi not found. Install NVIDIA drivers first."
    exit 1
fi
nvidia-smi
echo ""

echo "=== GPU query (UUID / name / PCI / temp) ==="
nvidia-smi --query-gpu=index,uuid,name,pci.bus_id,temperature.gpu,power.draw,power.limit \
    --format=csv
echo ""

V100_UUID=$(nvidia-smi --query-gpu=uuid,name --format=csv,noheader \
    | grep -i 'v100\|PG500' \
    | awk -F',' '{print $1}' \
    | tr -d ' ' \
    | head -1)

if [ -z "$V100_UUID" ]; then
    warn "Could not auto-detect V100 UUID. Check nvidia-smi output above and set V100_UUID manually."
else
    ok "Detected V100 UUID: $V100_UUID"
fi
echo ""

echo "=== Loaded fan/EC modules ==="
lsmod | grep -E 'nct668[0-9]|nct669[0-9]|nuvoton' || echo "(none matching nct668x/nct669x)"
echo ""

# ─── PHASE 2: HWMON INSPECTION ───────────────────────────────────────────────

say "PHASE 2 — hwmon driver inspection"
echo ""

echo "=== All hwmon devices ==="
for d in /sys/class/hwmon/hwmon*; do
    name=$(cat "$d/name" 2>/dev/null || echo "(unknown)")
    printf "%s  name=%s\n" "$d" "$name"
done
echo ""

NCT_PATH=""
for d in /sys/class/hwmon/hwmon*; do
    name=$(cat "$d/name" 2>/dev/null)
    if [ "$name" = "nct6687" ]; then
        NCT_PATH="$d"
        break
    fi
done

if [ -z "$NCT_PATH" ]; then
    warn "nct6687 hwmon not found."
    echo ""
    echo "=== Checking for nct6683 (in-tree, read-only) ==="
    for d in /sys/class/hwmon/hwmon*; do
        name=$(cat "$d/name" 2>/dev/null)
        if [ "$name" = "nct6683" ]; then
            echo "Found nct6683 at $d — this module must be blacklisted."
        fi
    done
    echo ""
    echo "To install the writable nct6687d driver:"
    echo "  1. sudo apt install dkms build-essential linux-headers-\$(uname -r)"
    echo "  2. git clone https://github.com/Fred78290/nct6687d"
    echo "  3. cd nct6687d && sudo make dkms-install"
    echo "  4. echo 'blacklist nct6683' | sudo tee /etc/modprobe.d/nct6683-blacklist.conf"
    echo "  5. echo 'options nct6687 msi_fan_brute_force=1' | sudo tee /etc/modprobe.d/nct6687.conf"
    echo "  6. sudo modprobe -r nct6683 2>/dev/null; sudo modprobe nct6687 msi_fan_brute_force=1"
    echo "  7. Re-run this discovery script."
    echo ""
    exit 1
else
    ok "Found nct6687 hwmon at: $NCT_PATH"
fi
echo ""

echo "=== dmesg: nct6687/hwmon messages ==="
dmesg | grep -Ei 'nct668|nuvoton|hwmon' | tail -30
echo ""

# Check for MSI alt configuration confirmation
if dmesg | grep -qi 'msi.*alt\|alternative.*fan\|msi_fan_brute'; then
    ok "dmesg confirms MSI alternative fan configuration is active."
else
    warn "No MSI alt configuration message found in dmesg. Check module options."
    echo "  Expected: 'Detected MSI board; using alternative fan configuration'"
    echo "  Verify: cat /sys/module/nct6687/parameters/msi_fan_brute_force"
    cat /sys/module/nct6687/parameters/msi_fan_brute_force 2>/dev/null || echo "  (parameter file not found)"
fi
echo ""

echo "=== fan_control_watchdog availability ==="
WD_PATH="$NCT_PATH/fan_control_watchdog"
if [ -e "$WD_PATH" ]; then
    ok "fan_control_watchdog present at $WD_PATH"
    ls -la "$WD_PATH"
else
    warn "fan_control_watchdog NOT present. Watchdog failsafe will not be available."
    echo "  This is expected only when msi_fan_brute_force=1 is active."
    echo "  If missing, verify the module was loaded with msi_fan_brute_force=1."
fi
echo ""

# ─── PHASE 3: FAN CHANNEL MAPPING ────────────────────────────────────────────

say "PHASE 3 — Fan channel mapping (finding physical SYS_FAN4)"
echo ""

echo "=== All fan/pwm channels with current values ==="
printf "%-30s %-12s %s\n" "Channel" "Value" "Writable?"
printf "%-30s %-12s %s\n" "-------" "-----" "---------"

for ch in "$NCT_PATH"/fan*_input "$NCT_PATH"/pwm* "$NCT_PATH"/pwm*_enable; do
    [ -e "$ch" ] || continue
    name=$(basename "$ch")
    val=$(cat "$ch" 2>/dev/null || echo "ERROR")
    if [ -w "$ch" ]; then
        writable="yes"
    else
        writable="no (read-only)"
    fi
    printf "%-30s %-12s %s\n" "$name" "$val" "$writable"
done
echo ""

echo "=== RPM readings snapshot (fan*_input) ==="
echo "The V100 blower (~4700 RPM at idle) should stand out vs case fans (~500-1500 RPM)."
echo ""
for f in "$NCT_PATH"/fan*_input; do
    [ -e "$f" ] || continue
    name=$(basename "$f")
    rpm=$(cat "$f" 2>/dev/null || echo "ERROR")
    idx="${name%_input}"
    idx="${idx#fan}"
    bar=""
    if [ "$rpm" -gt 0 ] 2>/dev/null; then
        if [ "$rpm" -gt 3000 ]; then
            bar="${RED}[HIGH RPM — candidate for V100 blower]${RESET}"
        elif [ "$rpm" -gt 800 ]; then
            bar="${GREEN}[moderate]${RESET}"
        else
            bar="[low]"
        fi
    fi
    printf "  fan%s_input = %s RPM  %b\n" "$idx" "$rpm" "$bar"
done
echo ""

# Identify high-RPM candidates
CANDIDATES=""
for f in "$NCT_PATH"/fan*_input; do
    [ -e "$f" ] || continue
    rpm=$(cat "$f" 2>/dev/null || echo "0")
    if [ "$rpm" -gt 3000 ] 2>/dev/null; then
        name=$(basename "$f")
        idx="${name%_input}"
        idx="${idx#fan}"
        CANDIDATES="$CANDIDATES $idx"
    fi
done

if [ -z "$CANDIDATES" ]; then
    warn "No fan channel reads > 3000 RPM. The V100 blower may not be reporting tach."
    echo "We will need to identify it by bump-testing each pwm channel."
    CANDIDATES="1 2 3 4 5 6 7 8"
else
    ok "High-RPM candidate channel(s): $CANDIDATES"
fi
echo ""

# ─── PHASE 3b: BUMP-TEST (OPTIONAL, INTERACTIVE) ─────────────────────────────

say "PHASE 3b — Bump-test to identify V100 blower channel"
echo ""
echo "We will briefly increase each candidate PWM channel to 255."
echo "Watch/listen for the V100 blower (the loud one on the GPU card) to spin up."
echo ""
warn "This will NOT reduce any fan speed. We only increase, then immediately restore."
warn "Do NOT test CPU_FAN or PUMP channels."
echo ""

if ! confirm "Proceed with bump-test on candidates: [$CANDIDATES ]?"; then
    say "Skipping bump-test. Set pwm_channel manually in the config after reviewing RPM data above."
    exit 0
fi

echo ""

IDENTIFIED_CHANNEL=""
for idx in $CANDIDATES; do
    pwm_path="$NCT_PATH/pwm${idx}"
    enable_path="$NCT_PATH/pwm${idx}_enable"
    fan_path="$NCT_PATH/fan${idx}_input"

    [ -e "$pwm_path" ] || continue
    [ -w "$pwm_path" ] || { warn "pwm${idx} is not writable, skipping."; continue; }

    orig_pwm=$(cat "$pwm_path" 2>/dev/null || echo "")
    orig_enable=$(cat "$enable_path" 2>/dev/null || echo "")
    orig_rpm=$(cat "$fan_path" 2>/dev/null || echo "0")

    echo "---"
    printf "Testing pwm%s (current PWM=%s, enable=%s, RPM=%s)\n" \
        "$idx" "$orig_pwm" "$orig_enable" "$orig_rpm"

    if ! confirm "  Bump pwm${idx} to 255 briefly?"; then
        echo "  Skipped."
        continue
    fi

    # Switch to manual and set 255
    printf "  Setting pwm%s_enable=1 (manual)... " "$idx"
    echo 1 > "$enable_path" 2>/dev/null && echo "ok" || { echo "FAILED"; continue; }

    printf "  Setting pwm%s=255... " "$idx"
    echo 255 > "$pwm_path" 2>/dev/null && echo "ok" || { echo "FAILED"; }

    echo "  Waiting 4 seconds — watch/listen for blower change..."
    sleep 4

    new_rpm=$(cat "$fan_path" 2>/dev/null || echo "0")
    printf "  RPM before: %s  after: %s\n" "$orig_rpm" "$new_rpm"

    # Restore
    printf "  Restoring pwm%s=%s, enable=%s... " "$idx" "$orig_pwm" "$orig_enable"
    echo "$orig_pwm" > "$pwm_path" 2>/dev/null
    echo "$orig_enable" > "$enable_path" 2>/dev/null
    echo "restored."

    echo ""
    if confirm "  Did the V100 blower speed up noticeably on pwm${idx}?"; then
        IDENTIFIED_CHANNEL="$idx"
        ok "User confirmed: physical SYS_FAN4 = Linux pwm${idx}"
        break
    fi
done

echo ""
say "PHASE 3 RESULT"
echo ""

if [ -n "$IDENTIFIED_CHANNEL" ]; then
    ok "Verified mapping: physical SYS_FAN4 = Linux pwm${IDENTIFIED_CHANNEL}"
    echo ""
    echo "Next step — update /etc/v100-fan-control.conf with:"
    echo ""
    echo "  [v100-fan-control]"
    if [ -n "$V100_UUID" ]; then
        echo "  gpu_uuid    = $V100_UUID"
    else
        echo "  gpu_uuid    = <GPU UUID from nvidia-smi above>"
    fi
    echo "  pwm_channel = pwm${IDENTIFIED_CHANNEL}"
    echo "  fan_channel = fan${IDENTIFIED_CHANNEL}_input"
    echo ""
    echo "Then run: sudo bash install-v100-fan-control.sh"
else
    warn "Channel not identified. Options:"
    echo "  1. Re-run this script after loading nct6687 with msi_fan_brute_force=1"
    echo "  2. Check if the blower is connected to a powered hub that ignores PWM from this header"
    echo "  3. The blower may use DC mode — verify electrical mode in BIOS vs driver"
    echo "  4. Manual identification: review the RPM table above; the ~4700 RPM entry is the blower"
fi
echo ""

echo "=== Full hwmon state at end of test ==="
for ch in "$NCT_PATH"/fan*_input "$NCT_PATH"/pwm[0-9] "$NCT_PATH"/pwm[0-9]_enable; do
    [ -e "$ch" ] || continue
    val=$(cat "$ch" 2>/dev/null || echo "ERROR")
    printf "  %s = %s\n" "$(basename "$ch")" "$val"
done
