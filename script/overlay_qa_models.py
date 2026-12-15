"""Fetch only the pinned, checksum-verified public models for overlay QA."""
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys


def fetch(url, dest, sha):
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not dest.is_file() or hashlib.sha256(dest.read_bytes()).hexdigest() != sha:
        subprocess.run(["curl", "-fsSL", "--retry", "3", "--max-time", "300", url, "-o", str(dest)], check=True)
    if hashlib.sha256(dest.read_bytes()).hexdigest() != sha:
        raise SystemExit(f"Checksum mismatch for {dest.name}")


if __name__ == "__main__":
    out = Path(sys.argv[1])
    catalog = (Path(__file__).resolve().parents[1] / "voxflow/src-tauri/src/models.rs").read_text(encoding="utf-8")
    block = catalog.split("const GIGAAM_ARTIFACTS:")[1].split("];")[0]
    base = re.search(r'base_url: "(https://huggingface.co/istupakov/gigaam-v3-onnx/resolve/[a-f0-9]+/)"', catalog)[1]
    files = re.findall(r'name: "([a-z0-9_.]+)",\s+size_bytes: [0-9_]+,\s+sha256: "([a-f0-9]{64})"', block)
    if len(files) != 4:
        raise SystemExit("GigaAM catalog format changed")
    for name, sha in files:
        fetch(base + name, out / name, sha)
    fetch("https://raw.githubusercontent.com/snakers4/silero-vad/b163605b3f44c3aadf28f97b125a2f7c461e9a7f/src/silero_vad/data/silero_vad.onnx",
          out / "silero_vad.onnx", "1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3")

    asr = json.loads((Path(__file__).resolve().parents[1] / "voxflow/src/asr-catalog.json").read_text(encoding="utf-8"))
    model = next(m for m in asr if m["name"] == "gigaam-v4-e2e-rnnt")
    for item in model["files"]:
        fetch(model["base_url"] + item["name"], out / "models" / model["name"] / item["name"], item["sha256"])
    fetch("https://raw.githubusercontent.com/ggml-org/whisper.cpp/c331e9ca30b539cb5104150cabd654b6d6cd011c/samples/jfk.wav",
          out / "jfk.wav", "59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e")
