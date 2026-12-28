#!/usr/bin/env python3
"""Compare small VLMs as screenshot captioners: latency, memory, retrieval recall.

A throwaway benchmark helper (not part of the shipped daemon) to choose a
captioning model on *your* screenshots. For each candidate in models.json it:

  1. starts the candidate's server command (one model at a time),
  2. waits for GET /health on its port,
  3. captions every image in testset/frames/ with an OpenAI-compatible
     /v1/chat/completions request (JPEG data URI, long side <= 768 px),
  4. records per-caption latency and server process-tree RSS (idle and peak),
  5. scores caption-based retrieval on testset/queries.json with SQLite FTS5
     (Recall@5 and MRR), and
  6. writes captions_<name>.json per candidate and results.csv.

Inputs (see the *.example.json files in this folder):
  <testset>/frames/      50-100 screenshots (redact anything private)
  <testset>/queries.json [{"q": "blue shoes", "expect": ["frame_017.webp"]}, ...]
  models.json            [{"name": "candidate-a", "cmd": ["llama-server", ...], "port": 8090}, ...]

Dependencies:  pip install psutil requests pillow

Usage:
  python bench/vlm_compare.py
  python bench/vlm_compare.py --testset bench/testset --models bench/models.json --out-dir bench

GPU notes: tree RSS only measures system RAM. To compare GPU memory, run the
candidates with `-ngl > 0` and read VRAM separately, e.g.
  nvidia-smi --query-compute-apps=pid,used_memory --format=csv
Also record hardware, llama.cpp build, quantization, image size and prompt
with the results - all of them change the outcome.
"""

import argparse
import base64
import csv
import io
import json
import pathlib
import sqlite3
import statistics
import subprocess
import sys
import time

try:
    import psutil
    import requests
    from PIL import Image
except ImportError as exc:  # pragma: no cover - dependency hint
    sys.exit(
        f"Missing Python dependency: {exc.name}.\n"
        "Install the benchmark requirements with:  pip install psutil requests pillow"
    )

PROMPT = (
    "Describe the main objects, colors and scene in this screenshot in one or two "
    "factual sentences. Do not guess brand names or text you cannot clearly see."
)
MAX_PX = 768
IMAGE_SUFFIXES = {".png", ".jpg", ".jpeg", ".webp", ".bmp", ".gif", ".tif", ".tiff"}
CSV_FIELDS = [
    "model",
    "frames",
    "median_s",
    "p95_s",
    "idle_rss_mb",
    "peak_rss_mb",
    "recall@5",
    "mrr",
    "error",
]


def to_data_uri(path, max_px=MAX_PX):
    """Load an image, shrink its long side to max_px, and encode as JPEG data URI."""
    with Image.open(path) as im:
        im = im.convert("RGB")
        im.thumbnail((max_px, max_px))
        buf = io.BytesIO()
        im.save(buf, "JPEG", quality=85)
    return "data:image/jpeg;base64," + base64.b64encode(buf.getvalue()).decode("ascii")


def chat_ready(port):
    """Return True when the server on 127.0.0.1:port answers /health with 2xx."""
    try:
        r = requests.get(f"http://127.0.0.1:{port}/health", timeout=2)
        return r.ok
    except requests.RequestException:
        return False


def wait_ready(port, proc=None, timeout=180):
    t0 = time.time()
    while time.time() - t0 < timeout:
        if proc is not None and proc.poll() is not None:
            raise RuntimeError(
                f"server exited before becoming ready (exit code {proc.returncode})"
            )
        if chat_ready(port):
            return
        time.sleep(1)
    raise RuntimeError(f"server did not become ready on port {port} within {timeout}s")


def tree_rss_mb(proc):
    """Sum RSS (MB) over the server process and all of its descendants."""
    try:
        root = psutil.Process(proc.pid)
        procs = [root] + root.children(recursive=True)
    except psutil.Error:
        return 0.0
    total = 0
    for p in procs:
        try:
            if p.is_running():
                total += p.memory_info().rss
        except psutil.Error:
            pass
    return total / 1e6


def caption(port, data_uri, prompt=PROMPT, max_tokens=80, timeout=300):
    body = {
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": data_uri}},
                ],
            }
        ],
        "max_tokens": max_tokens,
        "temperature": 0.1,
    }
    try:
        r = requests.post(
            f"http://127.0.0.1:{port}/v1/chat/completions",
            json=body,
            timeout=timeout,
        )
    except requests.RequestException as exc:
        raise RuntimeError(f"caption request failed: {exc}") from exc
    if not r.ok:
        raise RuntimeError(f"caption request failed with HTTP {r.status_code}: {r.text[:300]}")
    try:
        content = r.json()["choices"][0]["message"]["content"]
    except (ValueError, KeyError, IndexError, TypeError) as exc:
        raise RuntimeError(f"unexpected response shape: {r.text[:300]}") from exc
    if isinstance(content, list):
        content = " ".join(
            str(part.get("text", "")) for part in content if isinstance(part, dict)
        )
    return str(content).strip()


def _fts_terms(query):
    """Turn a natural-language query into a safe FTS5 OR expression."""
    words = []
    for word in query.replace('"', " ").split():
        word = word.strip()
        if word:
            words.append('"' + word + '"')
    return " OR ".join(words)


def retrieval_scores(captions, queries):
    """Return (Recall@5, MRR) of caption FTS5 retrieval for labeled queries."""
    if not queries:
        return 0.0, 0.0
    db = sqlite3.connect(":memory:")
    db.execute("CREATE VIRTUAL TABLE c USING fts5(name UNINDEXED, caption)")
    db.executemany("INSERT INTO c VALUES (?, ?)", list(captions.items()))
    hits5, rr = 0, []
    for item in queries:
        expect = set(item.get("expect", []))
        terms = _fts_terms(str(item.get("q", "")))
        rows = []
        if terms and captions:
            try:
                rows = [
                    r[0]
                    for r in db.execute(
                        "SELECT name FROM c WHERE c MATCH ? ORDER BY rank LIMIT 5",
                        (terms,),
                    )
                ]
            except sqlite3.Error as exc:
                print(f"  warning: FTS query failed for {item.get('q')!r}: {exc}", file=sys.stderr)
        ranks = [i + 1 for i, n in enumerate(rows) if n in expect]
        if ranks:
            hits5 += 1
            rr.append(1.0 / ranks[0])
        else:
            rr.append(0.0)
    db.close()
    n = len(queries)
    return hits5 / n, sum(rr) / n


def safe_name(name):
    keep = [c if (c.isalnum() or c in "-_.") else "_" for c in str(name)]
    out = "".join(keep).strip("._")
    return out or "model"


def write_results(path, rows):
    with open(path, "w", newline="", encoding="utf-8") as fh:
        w = csv.DictWriter(fh, fieldnames=CSV_FIELDS)
        w.writeheader()
        for row in rows:
            w.writerow({k: row.get(k, "") for k in CSV_FIELDS})


def load_json(path, hint):
    try:
        return json.loads(pathlib.Path(path).read_text(encoding="utf-8-sig"))
    except FileNotFoundError:
        sys.exit(f"Missing {path}. {hint}")
    except json.JSONDecodeError as exc:
        sys.exit(f"{path} is not valid JSON: {exc}")


def parse_args(argv=None):
    root = pathlib.Path(__file__).resolve().parent
    ap = argparse.ArgumentParser(
        description="Compare local VLM captioners on your screenshots (latency, memory, retrieval).",
    )
    ap.add_argument("--testset", type=pathlib.Path, default=root / "testset",
                    help="folder with frames/ and queries.json (default: bench/testset)")
    ap.add_argument("--models", type=pathlib.Path, default=root / "models.json",
                    help="JSON list of candidate servers (default: bench/models.json)")
    ap.add_argument("--out-dir", type=pathlib.Path, default=root,
                    help="where results.csv and captions_<name>.json are written (default: bench/)")
    ap.add_argument("--prompt", default=PROMPT, help="caption prompt sent with each screenshot")
    ap.add_argument("--timeout", type=float, default=300.0, help="per-caption request timeout in seconds")
    ap.add_argument("--ready-timeout", type=float, default=180.0,
                    help="seconds to wait for each server's /health")
    ap.add_argument("--max-px", type=int, default=MAX_PX, help="long side images are resized to")
    ap.add_argument("--limit", type=int, default=0,
                    help="caption at most this many frames (0 = all; useful for a quick smoke test)")
    return ap.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    testset = args.testset
    frames = sorted(
        p for p in (testset / "frames").glob("*") if p.suffix.lower() in IMAGE_SUFFIXES
    )
    queries = load_json(testset / "queries.json",
                        "Copy testset/queries.example.json and label your own queries/frames.")
    models = load_json(args.models,
                       "Copy models.example.json and edit the candidate server commands.")
    if args.limit > 0:
        frames = frames[: args.limit]
    if not frames:
        sys.exit(f"No screenshots found in {testset / 'frames'} (supported: {', '.join(sorted(IMAGE_SUFFIXES))}).")
    if not isinstance(queries, list) or not queries:
        sys.exit(f"{testset / 'queries.json'} must be a non-empty JSON list of {{q, expect}} items.")
    if not isinstance(models, list) or not models:
        sys.exit(f"{args.models} must be a non-empty JSON list of {{name, cmd, port}} items.")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    results_csv = args.out_dir / "results.csv"
    print(f"Testset : {testset}  ({len(frames)} frames, {len(queries)} queries)")
    print(f"Models  : {args.models}  ({len(models)} candidates)")

    out_rows = []
    for m in models:
        name = str(m.get("name") or "model")
        port = int(m.get("port") or 8090)
        cmd = [str(c) for c in m.get("cmd", [])]
        print(f"== {name}  (port {port})")
        row = {
            "model": name, "frames": len(frames), "median_s": "", "p95_s": "",
            "idle_rss_mb": "", "peak_rss_mb": "", "recall@5": "", "mrr": "", "error": "",
        }
        if not cmd:
            msg = "candidate has an empty 'cmd' list"
            print(f"  ERROR: {msg}", file=sys.stderr)
            row["error"] = msg
            out_rows.append(row)
            write_results(results_csv, out_rows)
            continue

        try:
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except OSError as exc:
            msg = f"could not start server: {exc}"
            print(f"  ERROR: {msg}", file=sys.stderr)
            row["error"] = msg
            out_rows.append(row)
            write_results(results_csv, out_rows)
            continue

        try:
            wait_ready(port, proc, timeout=args.ready_timeout)
            idle_mb = tree_rss_mb(proc)
            lat, caps = [], {}
            peak = idle_mb
            for i, f in enumerate(frames, 1):
                t0 = time.time()
                uri = to_data_uri(f, args.max_px)
                caps[f.name] = caption(port, uri, prompt=args.prompt, timeout=args.timeout)
                lat.append(time.time() - t0)
                peak = max(peak, tree_rss_mb(proc))
                if len(frames) >= 10 and (i % 10 == 0 or i == len(frames)):
                    print(f"  captioned {i}/{len(frames)} frames (last {lat[-1]:.2f}s)", flush=True)

            r5, mrr = retrieval_scores(caps, queries)
            caps_path = args.out_dir / f"captions_{safe_name(name)}.json"
            caps_path.write_text(json.dumps(caps, indent=2, ensure_ascii=False), encoding="utf-8")

            ordered = sorted(lat)
            row.update({
                "median_s": round(statistics.median(lat), 2),
                "p95_s": round(ordered[int(0.95 * (len(ordered) - 1))], 2),
                "idle_rss_mb": round(idle_mb),
                "peak_rss_mb": round(peak),
                "recall@5": round(r5, 3),
                "mrr": round(mrr, 3),
            })
            print(
                f"  median {row['median_s']}s  p95 {row['p95_s']}s  "
                f"idle RSS {row['idle_rss_mb']} MB  peak RSS {row['peak_rss_mb']} MB  "
                f"Recall@5 {row['recall@5']}  MRR {row['mrr']}  -> {caps_path}"
            )
        except Exception as exc:  # keep going with the other candidates
            msg = str(exc) or exc.__class__.__name__
            print(f"  ERROR: {msg}", file=sys.stderr)
            row["error"] = msg
        finally:
            # Always shut the candidate down so the next one gets the port back.
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(30)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    try:
                        proc.wait(10)
                    except subprocess.TimeoutExpired:
                        pass
        out_rows.append(row)
        write_results(results_csv, out_rows)

    print()
    header = f"{'model':<18} {'frames':>6} {'median_s':>8} {'p95_s':>6} {'idle_mb':>7} {'peak_mb':>7} {'rec@5':>6} {'mrr':>6}"
    print(header)
    print("-" * len(header))
    for r in out_rows:
        if r.get("error"):
            print(f"{r['model']:<18} ERROR: {r['error']}")
        else:
            print(
                f"{r['model']:<18} {r['frames']:>6} {r['median_s']:>8} {r['p95_s']:>6} "
                f"{r['idle_rss_mb']:>7} {r['peak_rss_mb']:>7} {r['recall@5']:>6} {r['mrr']:>6}"
            )
    print(f"\nWrote {results_csv}")
    print(
        "Next: read results.csv, pick the smallest model clearing your Recall@5 target with "
        "acceptable latency/RSS, then manually review ~30 captions per finalist in "
        f"{args.out_dir}/captions_<name>.json for hallucinations and blind spots."
    )
    # Non-zero exit only when every candidate failed.
    return 0 if any(not r.get("error") for r in out_rows) else 1


if __name__ == "__main__":
    sys.exit(main())
