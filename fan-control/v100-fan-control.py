#!/usr/bin/env python3
"""
V100 fan control daemon — MSI MAG X870E TOMAHAWK WIFI / MS-7E59
Controls ONLY the blower on physical SYS_FAN4 via nct6687 hwmon.
All other fan channels are left untouched.
"""

import configparser
import logging
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

CONFIG_PATH = "/etc/v100-fan-control.conf"

# Fan curve: [(temp_celsius, pwm_0_255), ...] ascending by temp
# Quiet at idle, aggressive ramp once temps climb under load
FAN_CURVE = [
    (34, 127),   # measured stable idle output at 34 C; never command lower
    (40, 153),   # 60%
    (50, 178),   # 70%
    (58, 210),   # 82%
    (65, 235),   # 92%
    (70, 255),   # 100%
]
PWM_MIN = 127           # lowest output verified live by tach (~2670 RPM)
PWM_MAX = 255
PWM_ON_ERROR = 255      # force max on any read failure
MAX_DECREASE_PER_CYCLE = 5   # slow ramp-down prevents hunting
POLL_INTERVAL = 2.0     # seconds between temp reads
WATCHDOG_TIMEOUT = 10   # arm watchdog for N seconds
WATCHDOG_REFRESH = 3    # refresh every N seconds
CRITICAL_TEMP = 80      # log CRITICAL at this temperature
FORCE_MAX_TEMP = 75     # force PWM_MAX at this temperature


def _setup_log(level_str: str) -> logging.Logger:
    level = getattr(logging, level_str.upper(), logging.INFO)
    logging.basicConfig(
        level=level,
        format="%(asctime)s %(levelname)-8s %(name)s: %(message)s",
        stream=sys.stdout,
    )
    return logging.getLogger("v100-fan")


def _find_hwmon(driver_name: str) -> Path:
    base = Path("/sys/class/hwmon")
    if not base.exists():
        raise RuntimeError("/sys/class/hwmon does not exist")
    for p in sorted(base.iterdir()):
        try:
            if (p / "name").read_text().strip() == driver_name:
                return p
        except OSError:
            continue
    raise RuntimeError(
        f"hwmon driver '{driver_name}' not found. "
        "Is nct6687 loaded with msi_fan_brute_force=1?"
    )


def _sysfs_read(path: Path) -> str:
    return path.read_text().strip()


def _sysfs_write(path: Path, value: str):
    path.write_text(value + "\n")


def _interpolate(temp: float) -> int:
    """Linear interpolation across FAN_CURVE breakpoints."""
    if temp <= FAN_CURVE[0][0]:
        return FAN_CURVE[0][1]
    if temp >= FAN_CURVE[-1][0]:
        return FAN_CURVE[-1][1]
    for i in range(len(FAN_CURVE) - 1):
        t0, p0 = FAN_CURVE[i]
        t1, p1 = FAN_CURVE[i + 1]
        if t0 <= temp <= t1:
            frac = (temp - t0) / (t1 - t0)
            return int(round(p0 + frac * (p1 - p0)))
    return PWM_MAX


def _get_gpu_temp(gpu_uuid: str, log: logging.Logger) -> int:
    """Query GPU temperature via nvidia-smi. Raises RuntimeError on any failure."""
    try:
        result = subprocess.run(
            [
                "nvidia-smi",
                f"--id={gpu_uuid}",
                "--query-gpu=temperature.gpu",
                "--format=csv,noheader,nounits",
            ],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except FileNotFoundError as e:
        raise RuntimeError("nvidia-smi not found") from e
    except subprocess.TimeoutExpired as e:
        raise RuntimeError("nvidia-smi timed out") from e

    if result.returncode != 0:
        raise RuntimeError(
            f"nvidia-smi exited {result.returncode}: {result.stderr.strip()}"
        )

    raw = result.stdout.strip()
    try:
        return int(raw)
    except ValueError as e:
        raise RuntimeError(f"Could not parse nvidia-smi output: {repr(raw)}") from e


class FanController:
    def __init__(self, cfg: dict, log: logging.Logger):
        self._log = log
        self._gpu_uuid = cfg["gpu_uuid"].strip()
        pwm_ch = cfg["pwm_channel"].strip()          # e.g. "pwm4"
        fan_ch = cfg.get("fan_channel", "").strip()  # e.g. "fan4_input"

        self._hwmon = _find_hwmon("nct6687")
        self._pwm_path = self._hwmon / pwm_ch
        self._pwm_enable_path = self._hwmon / f"{pwm_ch}_enable"

        if not self._pwm_path.exists():
            raise RuntimeError(f"PWM channel {self._pwm_path} does not exist")
        if not self._pwm_enable_path.exists():
            raise RuntimeError(f"PWM enable {self._pwm_enable_path} does not exist")
        if not os.access(self._pwm_path, os.W_OK):
            raise RuntimeError(f"PWM path {self._pwm_path} is not writable (run as root?)")

        self._fan_path = (self._hwmon / fan_ch) if fan_ch else None

        wd = self._hwmon / "fan_control_watchdog"
        self._watchdog_path = wd if wd.exists() else None

        self._shutdown = False
        self._current_pwm: int | None = None
        self._last_watchdog_refresh = 0.0
        self._last_critical_log = 0.0

        signal.signal(signal.SIGTERM, self._on_signal)
        signal.signal(signal.SIGINT, self._on_signal)

    def _on_signal(self, signum, frame):
        self._log.info(f"Signal {signum} received — initiating clean shutdown.")
        self._shutdown = True

    def _read_pwm(self) -> int:
        return int(_sysfs_read(self._pwm_path))

    def _read_rpm(self) -> int:
        if self._fan_path and self._fan_path.exists():
            try:
                return int(_sysfs_read(self._fan_path))
            except (OSError, ValueError):
                return -1
        return -1

    def _set_manual(self):
        _sysfs_write(self._pwm_enable_path, "1")

    def _set_auto(self):
        _sysfs_write(self._pwm_enable_path, "2")

    def _write_pwm(self, value: int):
        value = max(PWM_MIN, min(PWM_MAX, value))
        _sysfs_write(self._pwm_path, str(value))
        self._current_pwm = value

    def _touch_watchdog(self):
        if self._watchdog_path is None:
            return
        now = time.monotonic()
        if now - self._last_watchdog_refresh < WATCHDOG_REFRESH:
            return
        try:
            _sysfs_write(self._watchdog_path, str(WATCHDOG_TIMEOUT))
            self._last_watchdog_refresh = now
        except OSError as e:
            self._log.warning(f"Watchdog refresh failed: {e}")

    def _disarm_watchdog(self):
        if self._watchdog_path is None:
            return
        try:
            _sysfs_write(self._watchdog_path, "0")
            self._log.info("Watchdog disarmed.")
        except OSError as e:
            self._log.warning(f"Could not disarm watchdog: {e}")

    def _log_startup(self):
        try:
            r = subprocess.run(
                ["nvidia-smi", f"--id={self._gpu_uuid}",
                 "--query-gpu=uuid,name,pci.bus_id,temperature.gpu",
                 "--format=csv,noheader"],
                capture_output=True, text=True, timeout=10,
            )
            self._log.info(f"GPU: {r.stdout.strip()}")
        except Exception as e:
            self._log.warning(f"Could not query GPU info: {e}")

        self._log.info(f"hwmon path:  {self._hwmon}")
        self._log.info(f"PWM channel: {self._pwm_path.name} -> {self._pwm_path}")
        if self._fan_path:
            self._log.info(f"Fan RPM:     {self._fan_path.name} -> {self._fan_path}")
        if self._watchdog_path:
            self._log.info(f"Watchdog:    {self._watchdog_path} (timeout={WATCHDOG_TIMEOUT}s)")
        else:
            self._log.warning("Watchdog not available — daemon crash will not auto-restore firmware control")

        current_pwm = self._read_pwm()
        current_rpm = self._read_rpm()
        self._log.info(f"Initial state: PWM={current_pwm} RPM={current_rpm}")

        try:
            temp = _get_gpu_temp(self._gpu_uuid, self._log)
            self._log.info(f"Initial GPU temp: {temp} C")
        except RuntimeError as e:
            self._log.warning(f"Could not read initial GPU temp: {e}")

    def run(self):
        self._log_startup()
        self._log.info("Activating manual fan control.")
        self._set_manual()

        # Start at full speed; let ramp-down logic bring it to curve on first loop
        self._write_pwm(PWM_MAX)
        self._touch_watchdog()

        last_logged_pwm = PWM_MAX
        last_temp: int | None = None

        try:
            while not self._shutdown:
                t0 = time.monotonic()

                # Verify hwmon channel still exists
                if not self._pwm_path.exists():
                    self._log.critical(
                        f"{self._pwm_path} disappeared — exiting so watchdog restores firmware."
                    )
                    sys.exit(1)

                # Read GPU temp
                try:
                    temp = _get_gpu_temp(self._gpu_uuid, self._log)
                except RuntimeError as e:
                    self._log.error(f"GPU temp failure: {e} — forcing blower to max.")
                    self._write_pwm(PWM_MAX)
                    self._touch_watchdog()
                    time.sleep(POLL_INTERVAL)
                    continue

                # Critical temperature guard
                if temp >= CRITICAL_TEMP:
                    now = time.monotonic()
                    if now - self._last_critical_log >= 30:
                        self._log.critical(f"GPU OVER-TEMPERATURE: {temp} C")
                        self._last_critical_log = now

                # Compute target PWM
                if temp >= FORCE_MAX_TEMP:
                    target = PWM_MAX
                else:
                    target = _interpolate(float(temp))

                current = self._current_pwm if self._current_pwm is not None else self._read_pwm()

                # Immediate increase, slow decrease
                if target >= current:
                    new_pwm = target
                else:
                    new_pwm = max(target, current - MAX_DECREASE_PER_CYCLE)

                new_pwm = max(PWM_MIN, min(PWM_MAX, new_pwm))

                if new_pwm != current:
                    rpm = self._read_rpm()
                    self._log.info(
                        f"T={temp}°C  PWM {current}→{new_pwm}  RPM={rpm}"
                    )
                    self._write_pwm(new_pwm)
                    last_logged_pwm = new_pwm
                elif last_temp is not None and abs(temp - last_temp) >= 3:
                    # Log meaningful temp changes even when PWM unchanged
                    self._log.info(f"T={temp}°C  PWM={new_pwm} (unchanged)  RPM={self._read_rpm()}")

                last_temp = temp
                self._touch_watchdog()

                elapsed = time.monotonic() - t0
                remaining = POLL_INTERVAL - elapsed
                if remaining > 0:
                    time.sleep(remaining)

        finally:
            self._restore_auto()

    def _restore_auto(self):
        self._log.info("Restoring firmware automatic fan control.")
        try:
            self._set_auto()
            self._log.info("Firmware control restored.")
        except OSError as e:
            self._log.error(f"Failed to restore auto control: {e}")
        self._disarm_watchdog()


def _load_config(path: str) -> dict:
    if not os.path.exists(path):
        print(f"ERROR: Config not found: {path}", file=sys.stderr)
        print("Copy v100-fan-control.conf.template to that path and fill it in.", file=sys.stderr)
        sys.exit(1)
    p = configparser.ConfigParser()
    p.read(path)
    if "v100-fan-control" not in p:
        print(f"ERROR: Config missing [v100-fan-control] section: {path}", file=sys.stderr)
        sys.exit(1)
    return dict(p["v100-fan-control"])


def main():
    cfg = _load_config(CONFIG_PATH)

    log = _setup_log(cfg.get("log_level", "INFO"))

    for required in ("gpu_uuid", "pwm_channel"):
        val = cfg.get(required, "").strip()
        if not val or val.upper() in ("PLACEHOLDER", ""):
            log.error(f"Required config key '{required}' is not set. Run discover-fan-channel.sh first.")
            sys.exit(1)

    try:
        ctrl = FanController(cfg, log)
    except RuntimeError as e:
        log.error(f"Initialization failed: {e}")
        sys.exit(1)

    ctrl.run()


if __name__ == "__main__":
    main()
