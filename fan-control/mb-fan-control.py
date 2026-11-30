#!/usr/bin/env python3
"""
Motherboard/case fan control daemon — MSI MAG X870E TOMAHAWK WIFI
Controls case fan hub (Noctua Hub B) via nct6687 System temp sensor.
Quiet at all normal temps; only ramps hard if the board is actually hot.
"""

import configparser
import logging
import os
import signal
import sys
import time
from pathlib import Path

CONFIG_PATH = "/etc/mb-fan-control.conf"

# Intake-only curve — near-zero at idle, ramp only when board actually heats up
FAN_CURVE = [
    (38, 0),     #  0% — stopped at idle
    (45, 26),    # 10% — barely turning
    (55, 64),    # 25%
    (65, 128),   # 50%
    (75, 204),   # 80%
    (82, 255),   # 100% — on fire
]
PWM_MIN = 0             # Noctua fans support 0% (zero-RPM mode)
PWM_MAX = 255
PWM_ON_ERROR = 255
MAX_DECREASE_PER_CYCLE = 3   # slower ramp-down than blower — case is less urgent
POLL_INTERVAL = 4.0          # poll slower than V100 daemon


def _setup_log(level_str: str) -> logging.Logger:
    level = getattr(logging, level_str.upper(), logging.INFO)
    logging.basicConfig(
        level=level,
        format="%(asctime)s %(levelname)-8s %(name)s: %(message)s",
        stream=sys.stdout,
    )
    return logging.getLogger("mb-fan")


def _find_hwmon(driver_name: str) -> Path:
    base = Path("/sys/class/hwmon")
    for p in sorted(base.iterdir()):
        try:
            if (p / "name").read_text().strip() == driver_name:
                return p
        except OSError:
            continue
    raise RuntimeError(f"hwmon driver '{driver_name}' not found")


def _sysfs_read(path: Path) -> str:
    return path.read_text().strip()


def _sysfs_write(path: Path, value: str):
    path.write_text(value + "\n")


def _interpolate(temp: float) -> int:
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


class CaseFanController:
    def __init__(self, cfg: dict, log: logging.Logger):
        self._log = log
        pwm_ch = cfg["pwm_channel"].strip()      # pwm4
        fan_ch = cfg.get("fan_channel", "").strip()
        temp_ch = cfg.get("temp_channel", "temp2_input").strip()

        self._hwmon = _find_hwmon("nct6687")
        self._pwm_path = self._hwmon / pwm_ch
        self._pwm_enable_path = self._hwmon / f"{pwm_ch}_enable"
        self._temp_path = self._hwmon / temp_ch
        self._fan_path = (self._hwmon / fan_ch) if fan_ch else None

        for p, label in [(self._pwm_path, "pwm"), (self._temp_path, "temp")]:
            if not p.exists():
                raise RuntimeError(f"{label} path {p} does not exist")
        if not os.access(self._pwm_path, os.W_OK):
            raise RuntimeError(f"{self._pwm_path} not writable — run as root")

        self._shutdown = False
        self._current_pwm: int | None = None

        signal.signal(signal.SIGTERM, self._on_signal)
        signal.signal(signal.SIGINT, self._on_signal)

    def _on_signal(self, signum, frame):
        self._log.info(f"Signal {signum} — shutting down.")
        self._shutdown = True

    def _read_temp(self) -> float:
        raw = int(_sysfs_read(self._temp_path))
        return raw / 1000.0   # millidegrees → celsius

    def _read_rpm(self) -> int:
        if self._fan_path and self._fan_path.exists():
            try:
                return int(_sysfs_read(self._fan_path))
            except (OSError, ValueError):
                return -1
        return -1

    def _write_pwm(self, value: int):
        value = max(PWM_MIN, min(PWM_MAX, value))
        _sysfs_write(self._pwm_path, str(value))
        self._current_pwm = value

    def _set_manual(self):
        _sysfs_write(self._pwm_enable_path, "1")

    def _set_auto(self):
        _sysfs_write(self._pwm_enable_path, "2")

    def _log_startup(self):
        try:
            temp = self._read_temp()
            temp_label = _sysfs_read(self._temp_path.parent / self._temp_path.name.replace("_input", "_label"))
        except Exception:
            temp, temp_label = -1, "?"
        self._log.info(f"hwmon:        {self._hwmon}")
        self._log.info(f"PWM channel:  {self._pwm_path.name}")
        self._log.info(f"Temp sensor:  {self._temp_path.name} ({temp_label}) = {temp:.1f}°C")
        if self._fan_path:
            self._log.info(f"Fan RPM:      {self._fan_path.name} = {self._read_rpm()} RPM")
        self._log.info(f"Initial PWM:  {int(_sysfs_read(self._pwm_path))}")

    def run(self):
        self._log_startup()
        self._log.info("Activating manual case fan control.")
        self._set_manual()
        self._write_pwm(PWM_MAX)   # safe start

        last_temp: float | None = None
        last_critical = 0.0

        try:
            while not self._shutdown:
                t0 = time.monotonic()

                if not self._pwm_path.exists():
                    self._log.critical(f"{self._pwm_path} disappeared — exiting.")
                    sys.exit(1)

                try:
                    temp = self._read_temp()
                except (OSError, ValueError) as e:
                    self._log.error(f"Temp read failed: {e} — forcing max.")
                    self._write_pwm(PWM_MAX)
                    time.sleep(POLL_INTERVAL)
                    continue

                if temp >= 80:
                    now = time.monotonic()
                    if now - last_critical >= 60:
                        self._log.critical(f"MOTHERBOARD OVER-TEMP: {temp:.1f}°C")
                        last_critical = now

                target = _interpolate(temp)
                current = self._current_pwm or int(_sysfs_read(self._pwm_path))

                if target >= current:
                    new_pwm = target
                else:
                    new_pwm = max(target, current - MAX_DECREASE_PER_CYCLE)

                if new_pwm != current:
                    self._log.info(
                        f"MB={temp:.1f}°C  PWM {current}→{new_pwm}  RPM={self._read_rpm()}"
                    )
                    self._write_pwm(new_pwm)
                elif last_temp is not None and abs(temp - last_temp) >= 3:
                    self._log.info(f"MB={temp:.1f}°C  PWM={new_pwm} (stable)  RPM={self._read_rpm()}")

                last_temp = temp
                elapsed = time.monotonic() - t0
                rem = POLL_INTERVAL - elapsed
                if rem > 0:
                    time.sleep(rem)

        finally:
            self._log.info("Restoring firmware automatic fan control.")
            try:
                self._set_auto()
            except OSError as e:
                self._log.error(f"Failed to restore auto: {e}")
            self._log.info("Done.")


def main():
    if not os.path.exists(CONFIG_PATH):
        print(f"ERROR: {CONFIG_PATH} not found", file=sys.stderr)
        sys.exit(1)
    p = configparser.ConfigParser()
    p.read(CONFIG_PATH)
    if "mb-fan-control" not in p:
        print(f"ERROR: missing [mb-fan-control] section in {CONFIG_PATH}", file=sys.stderr)
        sys.exit(1)
    cfg = dict(p["mb-fan-control"])
    log = _setup_log(cfg.get("log_level", "INFO"))

    if not cfg.get("pwm_channel", "").strip():
        log.error("pwm_channel not set in config")
        sys.exit(1)

    try:
        ctrl = CaseFanController(cfg, log)
    except RuntimeError as e:
        log.error(f"Init failed: {e}")
        sys.exit(1)

    ctrl.run()


if __name__ == "__main__":
    main()
