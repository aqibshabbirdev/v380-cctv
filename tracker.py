#!/usr/bin/env python3
"""Motion detector + auto-tracker sidecar for v380rs.

Reads each camera's local HLS (produced by the Rust app) as low-res grey frames,
detects motion by frame differencing, and writes web/<cam>/motion.json
({motion, amount, box}). When web/<cam>/track.flag exists (Auto-track ON) it pans
the camera toward the motion using the Rust app's /ptz endpoints.
Light: low res, few fps, nice -n 19.
"""
import os, sys, json, time, subprocess, threading, urllib.request
from PIL import Image, ImageChops

HERE = os.path.dirname(os.path.abspath(__file__))
PORT = os.environ.get("V380_PORT", "8089")
W, H = 192, 108
FSZ = W * H
THRESH = 22        # per-pixel grey change
MIN_AMOUNT = 0.012 # fraction of pixels changed to count as motion
DEADZONE = 0.16
MOVE_GAP = 1.2     # seconds between auto-track moves


def post(path):
    try:
        req = urllib.request.Request(f"http://localhost:{PORT}/{path}", method="POST")
        urllib.request.urlopen(req, timeout=2).read()
    except Exception:
        pass


def track_on(cam):
    return os.path.exists(os.path.join(HERE, "web", cam, "track.flag"))


def run(cam):
    url = f"http://localhost:{PORT}/{cam}/index.m3u8"
    mpath = os.path.join(HERE, "web", cam, "motion.json")
    while True:
        p = subprocess.Popen(
            ["nice", "-n", "19", "ffmpeg", "-loglevel", "error", "-i", url, "-an",
             "-vf", f"fps=4,scale={W}:{H},format=gray", "-f", "rawvideo", "-"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        prev = None
        last_move = 0.0
        while True:
            buf = p.stdout.read(FSZ)
            if len(buf) < FSZ:
                break
            img = Image.frombytes("L", (W, H), buf)
            motion, box, amt = False, None, 0.0
            if prev is not None:
                d = ImageChops.difference(img, prev).point(lambda v: 255 if v > THRESH else 0)
                hist = d.histogram()
                changed = hist[255] if len(hist) > 255 else 0
                amt = changed / float(FSZ)
                bb = d.getbbox()
                if bb and amt > MIN_AMOUNT:
                    motion, box = True, bb
            prev = img
            data = {"motion": motion, "amount": round(amt, 4)}
            if box:
                data["box"] = [box[0] / W, box[1] / H,
                               (box[2] - box[0]) / W, (box[3] - box[1]) / H]
            try:
                with open(mpath, "w") as f:
                    f.write(json.dumps(data))
            except OSError:
                pass
            if motion and box and track_on(cam):
                cx = ((box[0] + box[2]) / 2) / W
                cy = ((box[1] + box[3]) / 2) / H
                now = time.time()
                if now - last_move > MOVE_GAP:
                    d = None
                    if cx < 0.5 - DEADZONE:
                        d = "left"
                    elif cx > 0.5 + DEADZONE:
                        d = "right"
                    elif cy < 0.5 - DEADZONE:
                        d = "up"
                    elif cy > 0.5 + DEADZONE:
                        d = "down"
                    if d:
                        post(f"ptz/{cam}/{d}")
                        last_move = now
        p.kill()
        time.sleep(3)


def main():
    watched = set()
    while True:   # read again and again: cameras can be added while this runs
        try:
            cams = json.load(open(os.path.join(HERE, "cameras.json")))["cameras"]
        except (OSError, ValueError, KeyError):
            cams = []
        for c in cams:
            if c["name"] not in watched:
                watched.add(c["name"])
                threading.Thread(target=run, args=(c["name"],), daemon=True).start()
        time.sleep(5)


if __name__ == "__main__":
    main()
