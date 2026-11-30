#!/bin/bash
# install-v100-fan-control.sh
#
# Installs the V100 fan control daemon to system paths.
# Does NOT enable or start the service automatically.
# Run discover-fan-channel.sh and fill in the config BEFORE running this.

BOLD='\033[1m'
RED='\033[0;31m'
YELLOW='\033[1;33m'
GREEN='\033[0;32m'
RESET='\033[0m'

say()  { printf "${BOLD}>>> %s${RESET}\n" "$*"; }
warn() { printf "${YELLOW}WARN: %s${RESET}\n" "$*"; }
err()  { printf "${RED}ERROR: %s${RESET}\n" "$*"; exit 1; }
ok()   { printf "${GREEN}OK: %s${RESET}\n" "$*"; }

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

# ── Validation ────────────────────────────────────────────────────────────────

say "Validating system..."

[ "$(id -u)" = "0" ] || err "Run as root: sudo bash $0"

BOARD=$(cat /sys/class/dmi/id/board_name 2>/dev/null)
[ "$BOARD" = "MS-7E59" ] || err "Board is '$BOARD', expected 'MS-7E59'. Wrong machine?"
ok "Board: $BOARD"

nvidia-smi --query-gpu=name --format=csv,noheader 2>/dev/null | grep -qi 'v100\|PG500' \
    || err "NVIDIA V100 not detected by nvidia-smi."
ok "V100 detected."

NCT_PATH=""
for d in /sys/class/hwmon/hwmon*; do
    if [ "$(cat "$d/name" 2>/dev/null)" = "nct6687" ]; then
        NCT_PATH="$d"; break
    fi
done
[ -n "$NCT_PATH" ] || err "nct6687 hwmon not found. Load the driver first (run discover-fan-channel.sh for instructions)."
ok "nct6687 hwmon: $NCT_PATH"

# Check config exists and is filled in
CONFIG_SRC="$SCRIPT_DIR/v100-fan-control.conf.template"
CONFIG_DST="/etc/v100-fan-control.conf"

if [ -f "$CONFIG_DST" ]; then
    say "Found existing config at $CONFIG_DST"
else
    say "Config not found at $CONFIG_DST — checking for template..."
    [ -f "$CONFIG_SRC" ] || err "No config template found at $CONFIG_SRC"
    warn "Copying template to $CONFIG_DST — you MUST edit it before starting the service."
    cp "$CONFIG_SRC" "$CONFIG_DST"
fi

# Validate config has been filled in
PLACEHOLDER_CHECK=$(grep -c "PLACEHOLDER" "$CONFIG_DST" || true)
if [ "$PLACEHOLDER_CHECK" -gt 0 ]; then
    err "Config $CONFIG_DST still contains PLACEHOLDER values. Run discover-fan-channel.sh first, then fill in gpu_uuid and pwm_channel."
fi

# Parse pwm_channel from config
PWM_CHANNEL=$(grep -E '^\s*pwm_channel\s*=' "$CONFIG_DST" \
    | sed 's/.*=\s*//' | tr -d ' \n')
[ -n "$PWM_CHANNEL" ] || err "pwm_channel not set in $CONFIG_DST"

PWM_PATH="$NCT_PATH/$PWM_CHANNEL"
[ -e "$PWM_PATH" ] || err "Configured pwm_channel '$PWM_CHANNEL' does not exist at $PWM_PATH. Re-run discover-fan-channel.sh."
[ -w "$PWM_PATH" ] || err "$PWM_PATH exists but is not writable."
ok "Verified: $PWM_PATH exists and is writable."

# ── Installation ──────────────────────────────────────────────────────────────

say "Installing files..."

DAEMON_SRC="$SCRIPT_DIR/v100-fan-control.py"
DAEMON_DST="/usr/local/sbin/v100-fan-control.py"
SERVICE_SRC="$SCRIPT_DIR/v100-fan-control.service"
SERVICE_DST="/etc/systemd/system/v100-fan-control.service"

[ -f "$DAEMON_SRC" ]  || err "Daemon not found: $DAEMON_SRC"
[ -f "$SERVICE_SRC" ] || err "Service file not found: $SERVICE_SRC"

install -m 755 "$DAEMON_SRC"  "$DAEMON_DST"
ok "Installed daemon: $DAEMON_DST"

install -m 644 "$SERVICE_SRC" "$SERVICE_DST"
ok "Installed service: $SERVICE_DST"

systemctl daemon-reload
ok "systemd daemon-reload complete."

# ── Summary ───────────────────────────────────────────────────────────────────

say "Installation complete."
echo ""
echo "The service is installed but NOT started or enabled."
echo "Follow the test procedure in README-v100-fan-control.md before enabling at boot."
echo ""
echo "Commands:"
echo "  Status:   systemctl status v100-fan-control"
echo "  Start:    sudo systemctl start v100-fan-control"
echo "  Stop:     sudo systemctl stop v100-fan-control"
echo "  Enable:   sudo systemctl enable v100-fan-control   (only after testing passes)"
echo "  Disable:  sudo systemctl disable v100-fan-control"
echo "  Logs:     journalctl -u v100-fan-control -f"
echo ""
echo "Foreground test (Ctrl-C to stop and verify auto-mode restore):"
echo "  sudo python3 $DAEMON_DST"
echo ""
echo "Manual BIOS control restore (emergency):"
echo "  sudo systemctl stop v100-fan-control"
echo "  echo 2 | sudo tee $NCT_PATH/${PWM_CHANNEL}_enable"
