import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time

root = Path(__file__).parent.resolve()
results = Path(os.environ["RUNNER_TEMP"]) / "results"
results.mkdir(exist_ok=True)
paths = {f"photo:{i}": f"test{i+1}.png" for i in range(54)}
(root / "media.json").write_text(json.dumps(paths))


def settled(process, different):
    start = time.monotonic()
    previous = None
    while time.monotonic() - start < 12:
        assert process.poll() is None, f"LoomDesktop exited with {process.returncode}"
        pixels = subprocess.check_output(["import", "-window", "root", "-depth", "8", "rgb:-"], timeout=8)
        if pixels == previous and pixels != different and time.monotonic() - start > 0.8:
            if len(set(pixels[::97])) > 94:
                return pixels
        previous = pixels
    raise RuntimeError("no changed and stable rendered frame")


def capture(app, theme, label):
    env = dict(os.environ, GPUI_RENDERER="cpu", XDG_SESSION_TYPE="x11")
    cmd = [app, root / "scroll.loom", "--theme", theme, "--media", root / "media.json", "--size", "600x640"]
    proc = subprocess.Popen(cmd, env=env)
    frames = []
    try:
        pixel = None
        for n in range(4):
            if n:
                subprocess.run(["xdotool", "mousemove", "250", "300", "click", "5"], timeout=5, check=True)
            pixel = settled(proc, pixel)
            checksum = hashlib.sha256(pixel).hexdigest()
            print(label, theme, n, checksum, flush=True)
            frames.append(pixel)
            subprocess.run(["import", "-window", "root", results / f"{theme}-{label}-{n}.png"], timeout=8, check=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=10)
    return frames


old, new = sys.argv[1:]
seen = set()
for theme in ("Day", "Night"):
    left = capture(old, theme, "before")
    right = capture(new, theme, "after")
    for n, (a, b) in enumerate(zip(left, right, strict=True)):
        if a != b:
            raise RuntimeError(f"{theme} scroll {n} has {sum(x!=y for x,y in zip(a,b))} changed RGB channels")
        seen.add(hashlib.sha256(a).hexdigest())
assert len(seen) == 8, "one of the themes or scroll positions was identical"
print("All eight distinct frames are byte-identical in both builds")
