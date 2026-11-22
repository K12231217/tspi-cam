#!/usr/bin/env python3
"""Validate one tspi-cam recording directory.

Usage:
    python3 tools/hil/check_record.py /mnt/rec/records/rec-XXXXXXXX-xxxx
    python3 tools/hil/check_record.py --min-fps 29.5 --min-imu-hz 205 DIR

Exit 0 = all checks pass; 1 = at least one check failed.
"""
from __future__ import annotations

import argparse
import csv
import json
import subprocess
import sys
from pathlib import Path

PASS = "PASS"
FAIL = "FAIL"


def numeric_rows(path: Path) -> list[list[float]]:
    rows: list[list[float]] = []
    if not path.exists():
        return rows
    for row in csv.reader(path.read_text().splitlines()):
        if not row:
            continue
        try:
            rows.append([float(cell) for cell in row])
        except ValueError:
            continue  # header
    return rows


def probe(path: Path) -> dict:
    if not path.exists():
        return {}
    cmd = ["ffprobe", "-v", "error", "-show_entries", "stream=codec_name,width,height", "-of", "json"]
    if path.suffix == ".h264":
        cmd[3:3] = ["-f", "h264"]
    try:
        out = subprocess.check_output(cmd + [str(path)], stderr=subprocess.STDOUT, text=True)
        streams = json.loads(out).get("streams", [])
        return streams[0] if streams else {}
    except (subprocess.CalledProcessError, json.JSONDecodeError) as exc:
        return {"error": str(exc)}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("record", type=Path)
    parser.add_argument("--min-fps", type=float, default=29.5)
    parser.add_argument("--min-imu-hz", type=float, default=205.0)
    args = parser.parse_args()

    index_path = args.record / "index.json"
    if not index_path.exists():
        print(f"{FAIL} missing index.json")
        return 1
    index = json.loads(index_path.read_text())
    frames = numeric_rows(args.record / "frames.csv")
    imu = numeric_rows(args.record / "imu.csv")
    mkv = args.record / "video.mkv"
    raw = args.record / "video.h264"
    video = mkv if mkv.exists() else raw

    checks: list[tuple[str, bool, str]] = []
    checks.append(("complete", index.get("complete") is True, str(index.get("complete"))))
    checks.append(("frames_count", len(frames) == index.get("frames"), f"{len(frames)} vs {index.get('frames')}"))
    checks.append(("imu_count", len(imu) == index.get("imu_samples"), f"{len(imu)} vs {index.get('imu_samples')}"))
    checks.append(("video_present", video.exists(), video.name))

    if len(frames) >= 2:
        t0, t1 = frames[0][1], frames[-1][1]
        active_fps = (len(frames) - 1) / ((t1 - t0) / 1e9) if t1 > t0 else 0.0
        checks.append(("frames_monotonic", all(b[1] > a[1] for a, b in zip(frames, frames[1:])), ""))
        checks.append((f"active_fps>={args.min_fps}", active_fps >= args.min_fps, f"{active_fps:.3f}"))
        checks.append(("frame_range", index.get("started_mono_ns", 0) <= t0 <= t1 <= index.get("ended_mono_ns", 1), ""))
    else:
        checks.append(("frames_min", False, f"{len(frames)}"))

    if len(imu) >= 2:
        i0, i1 = imu[0][0], imu[-1][0]
        imu_hz = (len(imu) - 1) / ((i1 - i0) / 1e9) if i1 > i0 else 0.0
        checks.append(("imu_monotonic", all(b[0] > a[0] for a, b in zip(imu, imu[1:])), ""))
        checks.append((f"imu_hz>={args.min_imu_hz}", imu_hz >= args.min_imu_hz, f"{imu_hz:.2f}"))
        checks.append(("imu_range", index.get("started_mono_ns", 0) <= i0 <= i1 <= index.get("ended_mono_ns", 1), ""))
    else:
        checks.append(("imu_min", False, f"{len(imu)}"))

    dropped = index.get("dropped", {})
    checks.append(("gap_frames==0", dropped.get("gap_frames") == 0, str(dropped.get("gap_frames"))))
    checks.append(("queue_dropped==0", dropped.get("queue_dropped") == 0, str(dropped.get("queue_dropped"))))
    checks.append(("no_errors", index.get("errors") == [], str(index.get("errors"))))

    stream = probe(video)
    checks.append(("codec", stream.get("codec_name") == index.get("codec"), f"{stream.get('codec_name')} vs {index.get('codec')}"))
    checks.append(("width", stream.get("width") == index.get("width"), f"{stream.get('width')} vs {index.get('width')}"))
    checks.append(("height", stream.get("height") == index.get("height"), f"{stream.get('height')} vs {index.get('height')}"))

    failed = 0
    print(f"record: {args.record}")
    print(f"video:  {video.name} ({video.stat().st_size} bytes)" if video.exists() else "video: MISSING")
    for name, ok, detail in checks:
        print(f"  [{PASS if ok else FAIL}] {name}" + (f" = {detail}" if detail else ""))
        if not ok:
            failed += 1
    print(f"result: {PASS if failed == 0 else FAIL} ({failed} failed)")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
