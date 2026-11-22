#!/usr/bin/env python3
"""Solve an actioncal session on the PC (OpenCV + NumPy).

Usage:
    python tools/calib/solve.py /mnt/rec/records/calib/session-XXXXXXXX \
        -o calibration.json

Board sessions contain raw NV12 checkerboard frames and IMU CSV. This script
computes camera intrinsics, a rotation-only camera<-IMU extrinsic, and the
camera-IMU time offset. It intentionally does not estimate translation: the
lever arm is centimetres and irrelevant for gyro stabilisation.
"""
from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path

import numpy as np

try:
    import cv2
except ImportError:
    sys.exit("opencv-python is required: python -m pip install opencv-python-headless numpy")


def load_meta(session: Path) -> dict:
    return json.loads((session / "meta.json").read_text())


def read_csv(path: Path) -> np.ndarray:
    rows = []
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("t_mono_ns") or line.startswith("frame_id"):
            continue
        rows.append([float(x) for x in line.split(",")])
    return np.asarray(rows, dtype=np.float64)


def nv12_to_bgr(path: Path, width: int, height: int, stride: int) -> np.ndarray:
    data = np.fromfile(path, dtype=np.uint8)
    need = stride * height + stride * (height // 2)
    if data.size < need:
        raise ValueError(f"{path}: {data.size} bytes, need {need}")
    if stride != width:
        raise ValueError(f"{path}: stride {stride} != width {width} is not supported yet")
    raw = data[:need].reshape(height + height // 2, stride)
    return cv2.cvtColor(raw, cv2.COLOR_YUV2BGR_NV12)


def object_points(cols: int, rows: int, square_mm: float) -> np.ndarray:
    square_m = square_mm / 1000.0
    pts = np.zeros((cols * rows, 3), np.float32)
    grid = np.mgrid[0:cols, 0:rows].T.reshape(-1, 2)
    pts[:, :2] = grid * square_m
    return pts


def find_corners(image: np.ndarray, pattern: tuple[int, int]) -> np.ndarray | None:
    gray = cv2.cvtColor(image, cv2.COLOR_BGR2GRAY)
    found, corners = cv2.findChessboardCorners(
        gray, pattern, flags=cv2.CALIB_CB_ADAPTIVE_THRESH + cv2.CALIB_CB_NORMALIZE_IMAGE
    )
    if not found:
        return None
    criteria = (cv2.TERM_CRITERIA_EPS + cv2.TERM_CRITERIA_MAX_ITER, 50, 1e-4)
    return cv2.cornerSubPix(gray, corners, (11, 11), (-1, -1), criteria)


def solve_intrinsics(session: Path, meta: dict, pattern: tuple[int, int]) -> tuple:
    objp = object_points(pattern[0], pattern[1], meta["checkerboard"]["square_mm"])
    object_points = []
    image_points = []
    width, height, stride = meta["width"], meta["height"], meta["stride"]
    for path in sorted((session / "stills").glob("*.nv12"), key=lambda p: int(p.stem)):
        try:
            image = nv12_to_bgr(path, width, height, stride)
        except ValueError:
            continue
        corners = find_corners(image, pattern)
        if corners is None:
            print(f"  skip {path.name}: checkerboard not found")
            continue
        object_points.append(objp)
        image_points.append(corners)
    if len(object_points) < 8:
        raise SystemExit(f"need at least 8 stills with corners, got {len(object_points)}")
    rms, camera, dist, _, _ = cv2.calibrateCamera(
        object_points, image_points, (width, height), None, None
    )
    return camera, dist, rms, len(object_points)


def kabsch(camera_vectors: np.ndarray, imu_vectors: np.ndarray) -> np.ndarray:
    """R minimising ||camera - R @ imu|| for paired row vectors."""
    h = imu_vectors.T @ camera_vectors
    u, _, vt = np.linalg.svd(h)
    r = vt.T @ u.T
    if np.linalg.det(r) < 0:
        vt[-1, :] *= -1
        r = vt.T @ u.T
    return r


def solve_motion(session: Path, meta: dict, camera: np.ndarray, dist: np.ndarray) -> tuple:
    pattern = (meta["checkerboard"]["cols"], meta["checkerboard"]["rows"])
    objp = object_points(pattern[0], pattern[1], meta["checkerboard"]["square_mm"])
    width, height, stride = meta["width"], meta["height"], meta["stride"]
    frames = read_csv(session / "motion.csv")
    if frames.shape[0] < 10:
        raise SystemExit("motion sequence has too few checkerboard frames")
    poses = []
    for path in sorted((session / "motion").glob("*.nv12"), key=lambda p: int(p.stem)):
        try:
            image = nv12_to_bgr(path, width, height, stride)
        except ValueError:
            continue
        corners = find_corners(image, pattern)
        if corners is None:
            continue
        ok, rvec, tvec = cv2.solvePnP(objp, corners, camera, dist)
        if not ok:
            continue
        r, _ = cv2.Rodrigues(rvec)
        poses.append((path.stem, r))
    if len(poses) < 8:
        raise SystemExit(f"need at least 8 motion poses, got {len(poses)}")

    # Camera angular velocity from relative rotations. Timestamps are in the
    # motion.csv order; filenames are zero-padded indices.
    times = {f"{int(row[0]):03d}": row[1] * 1e-9 for row in frames}
    omega_c = []
    t_c = []
    for (name_a, r_a), (name_b, r_b) in zip(poses, poses[1:]):
        if name_a not in times or name_b not in times:
            continue
        dt = times[name_b] - times[name_a]
        if dt <= 0:
            continue
        dr = r_a.T @ r_b
        rvec, _ = cv2.Rodrigues(dr)
        omega_c.append(rvec.reshape(3) / dt)
        t_c.append(0.5 * (times[name_a] + times[name_b]))
    omega_c = np.asarray(omega_c)
    t_c = np.asarray(t_c)

    imu = read_csv(session / "motion_imu.csv")
    if imu.shape[0] < 10:
        raise SystemExit("motion_imu.csv is too short")
    t_i = imu[:, 0] * 1e-9
    omega_i = imu[:, 1:4]

    best = None
    for delta in np.arange(-0.20, 0.2001, 0.001):
        tq = t_c + delta
        if tq.min() < t_i.min() or tq.max() > t_i.max():
            continue
        wi = np.column_stack([np.interp(tq, t_i, omega_i[:, k]) for k in range(3)])
        r = kabsch(omega_c, wi)
        residual = float(np.sqrt(np.mean(np.sum((omega_c - wi @ r.T) ** 2, axis=1))))
        if best is None or residual < best[0]:
            best = (residual, r, float(delta))
    if best is None:
        raise SystemExit("no time offset fits the IMU/camera overlap")
    residual, r_ci, delta = best
    return r_ci, delta, residual, len(poses)


def imu_bias(session: Path) -> dict:
    path = session / "static_imu.csv"
    if not path.exists():
        return {"gyro": [0.0, 0.0, 0.0], "accel": [0.0, 0.0, 0.0]}
    data = read_csv(path)
    return {
        "gyro": data[:, 1:4].mean(axis=0).tolist(),
        "accel": data[:, 4:7].mean(axis=0).tolist(),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("session", type=Path)
    parser.add_argument("-o", "--output", type=Path, default=Path("calibration.json"))
    args = parser.parse_args()

    meta = load_meta(args.session)
    pattern = (meta["checkerboard"]["cols"], meta["checkerboard"]["rows"])
    print(f"session {args.session}: {meta['width']}x{meta['height']}")
    camera, dist, rms, stills = solve_intrinsics(args.session, meta, pattern)
    r_ci, delta, residual, motion = solve_motion(args.session, meta, camera, dist)
    bias = imu_bias(args.session)

    fx, fy = float(camera[0, 0]), float(camera[1, 1])
    cx, cy = float(camera[0, 2]), float(camera[1, 2])
    calibration = {
        "camera": {
            "intrinsics": {
                "fx": fx,
                "fy": fy,
                "cx": cx,
                "cy": cy,
                "dist": [float(x) for x in dist.reshape(-1)],
            },
            "width": meta["width"],
            "height": meta["height"],
        },
        "camera_imu": {
            "extrinsics": {
                "rotation": r_ci.tolist(),
                "translation": [0.0, 0.0, 0.0],
            },
            "time_offset_s": delta,
        },
        "imu": {
            "bias": bias,
            "mounting_rotation": [0.0, 0.0, 0.0, 1.0],
        },
        "meta": {
            "source_session": str(args.session),
            "stills_used": stills,
            "motion_poses": motion,
            "reprojection_rms_px": float(rms),
            "angular_velocity_rms": residual,
        },
    }
    args.output.write_text(json.dumps(calibration, indent=2) + "\n")
    print(
        f"intrinsics fx={fx:.1f} fy={fy:.1f} cx={cx:.1f} cy={cy:.1f} "
        f"rms={rms:.3f}px"
    )
    print(f"R_ci time_offset={delta * 1000:.2f}ms residual={residual:.3f} rad/s")
    print(f"wrote {args.output}")
    if rms > 0.5:
        print("WARNING: reprojection RMS > 0.5 px", file=sys.stderr)
    if residual > math.radians(5.0):
        print("WARNING: angular velocity residual > 5 deg/s", file=sys.stderr)


if __name__ == "__main__":
    main()
