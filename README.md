# LeanRecall

LeanRecall is a low-footprint, local-only screen history for Windows. It
periodically screenshots the desktop, keeps a frame only when the screen
actually changed, extracts text with the built-in Windows OCR engine, stores
everything in SQLite (FTS5) with lossy WebP thumbnails, and serves a small web
UI on `127.0.0.1`.

Optional workers can add an **AI description** of image-heavy frames (a small
vision-language model via `llama-server`) and **semantic search** (any local
OpenAI-compatible embeddings endpoint). The daemon itself never loads a model:
workers run only while you are idle, on AC power, under an hourly budget, and
while CPU/GPU usage is low, then shut their model server down and exit.

Everything stays on the machine. The HTTP server binds loopback only, requires
a per-install token, validates `Host`/`Origin`, and sends no CORS headers.

## Install and run (Windows)

1. Download **`LeanRecall-Setup-0.1.0.exe`** from the
   [Releases](https://github.com/trasherr/leanrecall/releases/latest) page and
   double-click it. No admin rights, Rust toolchain, or other runtime is
   needed.
2. Click **Install**. The installer copies the app to
   `%LOCALAPPDATA%\Programs\LeanRecall`, creates a working `config.toml`, and
   adds **LeanRecall** shortcuts to the Desktop and Start Menu.
3. Keep **"Run LeanRecall now"** checked on the finish page (or double-click
   the **LeanRecall** shortcut later). It starts the background daemon and
   opens <http://127.0.0.1:8083/> in your default browser.

That's it - screen capture starts automatically, and the page updates as
frames are indexed. AI captions and semantic search are optional and off by
default; to enable them, edit `config.toml` in the install folder and restart
from the shortcut (see `config.example.toml` for the available options).

To uninstall, run **Uninstall LeanRecall** from the Start Menu (or Windows
Settings > Apps). Your `config.toml` is kept, so settings survive a reinstall;
delete `%LOCALAPPDATA%\LeanRecall` manually if you also want to remove captured
history.

## Features

- **Change-gated capture** - 64x36 luma signature compared over an 8x8 tile
  grid; no frame is written unless enough tiles changed. A force interval keeps
  slowly-changing screens from disappearing.
- **Windows OCR** - `Windows.Media.Ocr` through the `windows` crate, no
  external OCR binary. Optional language tag.
- **Compact storage** - lossy WebP images, SQLite WAL + FTS5, text dedupe by
  hash (a frame is still kept when pixels change; duplicate OCR text is not
  re-indexed).
- **Retention** - age-based image expiry, age-based row expiry, images-directory
  size cap (oldest first), hourly janitor, occasional `VACUUM` while idle.
- **Privacy gates** - pause/resume, idle auto-pause, lock-screen detection,
  process denylist (wildcards), window-title denylist (incognito windows by
  default).
- **Hybrid search** - OCR FTS and caption FTS merged with reciprocal-rank
  fusion, AND-then-OR query expansion, optional semantic fallback from stored
  embeddings.
- **Local UI** - day timeline, app filter, thumbnails, lightbox with full OCR
  text and AI captions, source badges, keyboard navigation, pause button.
- **Optional caption worker** - starts/stops `llama-server` itself, captions
  queued frames as JPEG data URIs, labels them `AI description`, respects
  idle/AC/lock/hourly-cap/load gates.
- **Optional enrich worker** - embeds OCR text through an OpenAI-compatible
  `/v1/embeddings` endpoint for fuzzy search.
- **Benchmarks** - a PowerShell footprint sampler and a Python VLM comparison
  harness (latency, RSS, Recall@5/MRR).

## Repository layout

```
core/                 shared library: config, db, search, http, platform, ...
daemon/               leanrecalld: capture loop, OCR, janitor, worker supervisor,
                      axum API and embedded web UI
caption/              caption worker binary (VLM -> "AI description")
enrich/               embedding worker binary
ui/                   index.html, style.css, app.js, favicon.svg (embedded)
bench/                run.ps1, vlm_compare.py, testset/models examples
config.example.toml   every config option, with defaults and comments
Cargo.toml            workspace (release profile tuned for size)
```

Binaries: `leanrecalld.exe` (daemon), `caption.exe`, `enrich.exe`. Size-tuned
release builds in the verified setup are roughly 3.7 MB, 3.6 MB and 2.5 MB.

## Prebuilt downloads

All release files are on the
[Releases](https://github.com/trasherr/leanrecall/releases/latest) page:

- `LeanRecall-Setup-0.1.0.exe` - **recommended**: the installer described
  above (per-user, no admin rights, shortcuts and uninstaller included).
- `leanrecall-v0.1.0-windows-x64.zip` - portable copy with the three
  executables, `config.example.toml`, `README.md`, `install.cmd` and the
  launcher script. Extract it and double-click `install.cmd` (set
  `LEANRECALL_INSTALL_DIR` to choose the target folder), or run
  `leanrecalld.exe --config config.toml` directly from the extracted folder.
- Individual self-contained binaries: `leanrecalld.exe`, `caption.exe`,
  `enrich.exe`.

The binaries need no Rust toolchain or runtime; they only use standard Windows
DLLs.

## Requirements

- Windows 10/11 x64.
- A Windows OCR language pack for the language you want to index (usually
  installed with the display language; see Troubleshooting).
- Rust 1.76 or newer. The workspace pins dependency versions that build on
  1.76.
- A C toolchain for the bundled native dependencies (SQLite, libwebp, BLAKE3,
  xcap): MinGW-w64 GCC works with the GNU host toolchain; MSVC Build Tools work
  with the MSVC host toolchain. The verified setup is Rust
  `1.76.0-x86_64-pc-windows-gnu` + MinGW-w64 GCC.
- Optional: `llama-server` (llama.cpp) plus a GGUF VLM for captions.
- Optional: any local OpenAI-compatible embeddings server for semantic search.
- Benchmarks only: Python 3.10+ with `psutil`, `requests`, `pillow`.

## Build

The verified Windows/GNU setup uses a GNU host toolchain so C dependencies are
compiled with MinGW-w64. In PowerShell:

```powershell
rustup toolchain install 1.76.0-x86_64-pc-windows-gnu

# Folder that contains gcc.exe, ar.exe, g++.exe (MinGW-w64).
$mingw = "C:\mingw64\bin"

$env:PATH = "$mingw;$env:PATH"
$env:RUSTUP_TOOLCHAIN = "1.76.0-x86_64-pc-windows-gnu"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "$mingw\gcc.exe"
$env:CC_x86_64_pc_windows_gnu = "$mingw\gcc.exe"
$env:AR_x86_64_pc_windows_gnu = "$mingw\ar.exe"

cargo build --release --workspace
```

The binaries land in `target\release\`. For development use
`cargo build --workspace` (debug) and `cargo test --workspace`.

If you use a different toolchain (for example current stable MSVC), the same
commands work as long as the C compiler is available; the exact crate pins in
`Cargo.toml` keep the dependency graph compatible with Rust 1.76.

## Quick start

1. Copy the example config and edit at least the data directory and, if you
   want captions, the model paths:

   ```powershell
   Copy-Item config.example.toml config.toml
   notepad config.toml
   ```

2. Start the daemon:

   ```powershell
   .\target\release\leanrecalld.exe --config config.toml
   ```

   Useful flags: `--data-dir <path>`, `--port <port>`, `--paused`,
   `-c/--config <path>`, `--help`, `--version`. Without `--config` the daemon
   uses `$env:LEANRECALL_CONFIG`, then `.\config.toml`, then built-in defaults.

3. Open <http://127.0.0.1:8083/>. Loading the page sets an HttpOnly
   `lr_token` cookie, so the UI can call the API without putting the token in
   JavaScript. The token is stored in `<data-dir>\token` for API clients:

   ```powershell
   $tok = Get-Content "$env:LOCALAPPDATA\LeanRecall\token"
   curl.exe -H "X-LR-Token: $tok" "http://127.0.0.1:8083/api/status"
   ```

4. Click **Pause** in the UI or `POST /api/pause` when you need to stop
   capture immediately. Pause is in-memory; use `pause_on_start = true` (or
   `--paused`) to start paused.

5. To start at login, create a Task Scheduler task that runs
   `leanrecalld.exe --config <absolute path to config.toml>` at logon of your
   account (it must run inside your interactive session to capture the screen).

### Data directory

Default: `%LOCALAPPDATA%\LeanRecall` (override with `[storage].data_dir` or
`--data-dir`). Relative paths in the config resolve against the config file's
folder.

```
<data-dir>/
  leanrecall.db          SQLite database (WAL; also -wal / -shm)
  token                  per-install API token (64 hex characters)
  images/YYYY/MM/DD/<timestamp>_<monitor>.webp
  logs/caption.log       caption worker stdout/stderr (when auto-spawned)
  logs/enrich.log        enrich worker stdout/stderr (when auto-spawned)
  logs/caption-server.log  managed llama-server output
```

## How it works

### Capture and change gate

A capture thread ticks every `[capture].interval_ms`. Each tick:

1. Checks pause, lock, idle and denylist gates.
2. Captures the foreground monitor (or every monitor with `all_monitors`).
3. Downsamples the image to a 64x36 luma signature and compares per-tile mean
   luma against the last **kept** frame. A tile counts as changed when its mean
   luma differs by at least `[gate].tile_delta`; the frame is kept when at
   least `[gate].min_tiles_changed` tiles changed.
4. If no frame has been kept for `[capture].force_every_s`, keeps one anyway
   (0 disables forcing).
5. Runs OCR, optionally downscales the stored image to `[storage].max_image_edge`
   (longest edge, 0 disables), encodes lossy WebP (`[storage].webp_quality`),
   writes the image atomically, and inserts the frame plus FTS row. If the OCR
   text hash equals the previous kept frame's text, the frame is still stored
   but the text is not re-indexed.
6. Computes a caption priority when captions are enabled: sparse text, a large
   visual change, or an "imagey" app (browsers, Photos) enqueue the frame.

Denylisted apps/titles are never captured. Session lock, idle beyond
`idle_pause_ms`, and the pause button stop the loop without touching the
database.

### Storage schema

- `frames` - timestamp, monitor, relative image path, app, title, text hash,
  text length, changed tiles. OCR text itself lives in FTS to avoid storing it
  twice.
- `frame_fts(text, app, title)` - FTS5 `unicode61` with extra token characters
  so strings like `0x80070005`, `ERR_CONNECTION_REFUSED` and
  `C:\path\file.rs` survive tokenization.
- `caption_queue`, `captions(frame_id, model, caption, ts)`,
  `caption_fts(caption, model UNINDEXED, frame_id UNINDEXED)`.
- `embed_queue`, `embeddings(frame_id, model, dim, vec, ts)` - little-endian
  `f32` BLOBs; cosine similarity is computed in Rust.
- `meta` - schema version, last vacuum time and similar bookkeeping.

The janitor runs at startup and hourly: expires images by age, enforces the
images-directory `max_gb` cap oldest-first, deletes frames and derived rows by
`keep_text_days`, checkpoints WAL, and vacuums only when idle, unlocked, on AC
power, and at most once a week.

### Search

`GET /api/search?q=...&mode=all|text|visual`:

- Terms are whitespace-separated; quoted phrases stay together; terms without
  letters or digits are dropped. Each term becomes an FTS5 quoted prefix query.
- `mode=all` searches OCR text and captions, `text` searches OCR only, `visual`
  searches captions only.
- The strict AND query runs first. With two or more terms and fewer than
  `min(limit, 5)` distinct hits, a weighted OR query is added (weight 0.55) and
  the response sets `expanded: true`.
- OCR and caption hits are fused with reciprocal-rank fusion (`k = 60`, weight
  1.0). Results are ordered by score, then timestamp desc, then id desc.
- If `[enrich].enabled` and an endpoint is configured, and a non-visual search
  still has fewer than `min(limit, 5)` hits, the query is embedded (timeout
  clamped to 5 s) and stored vectors with cosine >= 0.25 are fused with weight
  0.8. `vector_used: true` marks that fallback.
- `sources` is a list containing `ocr`, `caption` and/or `semantic`. Snippets
  are HTML-escaped with `<b>` highlights (semantic-only snippets are plain
  escaped text). Captions are always labeled as AI descriptions in the UI.

### Optional workers

The daemon's worker supervisor checks every second. A worker is spawned from
the daemon's own folder (`caption.exe` / `enrich.exe`) only when it is enabled,
`auto_spawn = true`, the queue has pending work, the session is unlocked, the
user has been idle for `idle_min_ms`, and (with `require_ac`) the machine is on
AC power. The caption worker additionally stops at `max_per_hour`. The daemon
passes `--config <config file>` (when one was loaded) and
`--data-dir <data dir>` to the worker and appends its output to
`<data-dir>/logs/<worker>.log`.

### Load gate

Heavy workers are also held back by `[load_gate]` so they do not compete with
games, video editors, renders or background builds:

- Every second the supervisor measures CPU usage (`GetSystemTimes` /
  `GetProcessTimes`) and GPU engine utilization (PDH `GPU Engine(*)\Utilization
  Percentage`) and averages them over `sample_s` seconds (default 5).
- LeanRecall's own load is excluded: the daemon, both workers and the caption
  inference server they start (including the configured `server_cmd`
  executable and descendants) are subtracted, so a running caption worker does
  not trip the gate on itself. If the GPU counter is unavailable (for example
  no supported GPU or a non-Windows host), GPU usage is unknown and ignored.
- A worker starts only while effective CPU `< max_cpu_pct` and effective GPU
  `< max_gpu_pct` (both default 30, and the sampling window must be full). If
  either limit is reached or a `pause_when_running` process is running, the
  worker status in `/api/status` and the UI is `busy` (shown as "system busy").
- While a worker is running it re-checks the gate between jobs. It stops
  cleanly (killing its inference server) once effective CPU or GPU rises above
  `max + hysteresis_pct` (default 40%), or a `pause_when_running` process
  appears. An in-flight caption finishes first (usually a few seconds).
- `pause_when_running` is an optional list of process names (case-insensitive
  `*`/`?` wildcards) for apps that should suppress workers even at low usage,
  for example `["blender.exe", "DaVinci Resolve.exe"]`.
- Thresholds, hysteresis, window and process list are read from
  `config.toml` at startup; restart the daemon after editing them.
  `/api/status` exposes the latest reading under `load_gate` (`cpu_pct` and
  `gpu_pct` are effective values; `cpu_total_pct` / `gpu_total_pct` include
  LeanRecall's own processes).

Exit handling: a clean exit starts a 30 s cooldown; a non-zero exit uses
exponential backoff starting at 60 s and capped at 30 min. Worker state is
visible in `/api/status` and the UI as `disabled`, `manual`, `waiting`,
`busy`, `capped`, `cooldown`, `backoff`, `running` or `stopped`.

## Configuration

`config.example.toml` lists every option with its default and a comment. The
main sections:

| Section | Key options (defaults) |
| --- | --- |
| `[server]` | `port` (8083) - loopback UI/API port |
| `[capture]` | `interval_ms` (2000), `idle_pause_ms` (300000; 0 disables), `force_every_s` (600), `all_monitors` (false), `pause_on_start` (false), `denylist_apps`, `denylist_title_contains` |
| `[gate]` | `tile_delta` (6), `min_tiles_changed` (2) |
| `[storage]` | `data_dir` (empty = `%LOCALAPPDATA%\LeanRecall`), `webp_quality` (70), `max_image_edge` (1920; 0 = native), `keep_images_days` (30), `keep_text_days` (180), `max_gb` (5.0) |
| `[ocr]` | `enabled` (true), `backend` (`windows`), `language` (empty = user profile) |
| `[caption]` | `enabled` (true), `auto_spawn` (true), `server_cmd` (`llama-server`), `model_path`, `mmproj_path`, `model_name` (`vlm`), `model` (empty = omit), `port` (8089), `n_gpu_layers` (0), `ctx` (2048), `manage_server` (true), `server_start_timeout_s` (120), `request_timeout_s` (300), `max_per_hour` (120), `max_image_px` (768), `max_tokens` (80), `idle_min_ms` (120000), `require_ac` (true), `prompt`, `sparse_text_chars` (80), `big_change_tiles` (12), `imagey_apps`, `max_tries` (2) |
| `[enrich]` | `enabled` (false), `auto_spawn` (true), `endpoint`, `model`, `model_name` (`default`), `api_key`, `batch_size` (16), `max_chars` (2000), `timeout_s` (120), `idle_min_ms` (120000), `require_ac` (true), `max_tries` (2) |
| `[load_gate]` | `enabled` (true), `max_cpu_pct` (30), `max_gpu_pct` (30), `hysteresis_pct` (10), `sample_s` (5), `pause_when_running` (empty) |

Values are clamped on load (for example `interval_ms >= 250`,
`webp_quality` 10-95, non-zero `max_image_edge` 320-16384, non-empty model
labels) so a typo cannot make the daemon spin or write invalid data. `--port` overrides `[server].port` and `--paused`
overrides `pause_on_start`.

## Caption worker and model setup

The caption worker expects an OpenAI-compatible chat endpoint that accepts
`image_url` content as a base64 JPEG data URI. `llama-server` with a multimodal
GGUF model and its `--mmproj` vision projector is the default:

1. Put the model and projector next to the config, for example
   `models\vlm.gguf` and `models\vlm-mmproj.gguf`.
2. Set `[caption].model_path` and `[caption].mmproj_path`.
3. Keep `manage_server = true`; the worker starts:

   ```
   llama-server -m <model> --mmproj <mmproj> --host 127.0.0.1 --port <port>
                -c <ctx> -ngl <n_gpu_layers> [extra_args...]
   ```

   waits for `/health` (up to `server_start_timeout_s`), captions queued
   frames, then stops the server and exits.
4. Or set `manage_server = false` and run a server yourself on the same port:

   ```powershell
   llama-server -m models\vlm.gguf --mmproj models\vlm-mmproj.gguf `
                --host 127.0.0.1 --port 8089 -c 2048 -ngl 0
   ```

Only frames that pass the caption policy are queued (sparse OCR text, a big
visual change, or an imagey app). The worker stops when the queue is empty,
the user becomes active, the session locks, AC power is lost, or the hourly
cap is reached. Failed captions are retried up to `max_tries`, then parked so
a poison frame cannot wedge the queue.

To run the worker manually (for testing):

```powershell
.\target\release\caption.exe --config config.toml --data-dir <data dir>
```

The worker reads the same config; `enabled = false` exits immediately.
`model_name` is the label stored with captions and used by search - changing it
hides older captions until they are re-captioned under the new label.

### Using Ollama instead of llama-server

The caption worker speaks the OpenAI-compatible HTTP API, so a local Ollama
server can be used as an already-running endpoint (the worker never starts or
stops Ollama). Pull a vision model, keep Ollama running (`ollama serve`, or the
tray app), and point the worker at Ollama's default port:

```powershell
ollama pull qwen2.5vl:3b
```

```toml
[caption]
enabled = true
auto_spawn = true
manage_server = false     # Ollama is already running
port = 11434              # Ollama's default port (127.0.0.1)
model = "qwen2.5vl:3b"    # exact name from `ollama list`; sent in the request
model_name = "qwen2.5vl:3b"  # label stored with captions and searched
```

`[caption].model` is optional for llama-server (which ignores it) and required
for Ollama's `/v1/chat/completions`. `model_path`/`mmproj_path` are not checked
when `manage_server = false`. The readiness probe accepts `GET /health`
returning 2xx or 404 (Ollama answers 404 there), and Ollama receives the
screenshot as a base64 JPEG `image_url` data URI. Nothing else changes:
gating, hourly cap, retries and storage label still apply.

For semantic search through Ollama as well:

```powershell
ollama pull nomic-embed-text
```

```toml
[enrich]
enabled = true
endpoint = "http://127.0.0.1:11434/v1/embeddings"
model = "nomic-embed-text"
model_name = "nomic-embed-text"
```

## Embedding worker and semantic search

`[enrich]` is disabled by default. Point it at a local OpenAI-compatible
`/v1/embeddings` endpoint (for example `llama-server --embeddings`), set
`enabled = true`, and keep `model_name` stable:

```toml
[enrich]
enabled = true
endpoint = "http://127.0.0.1:8090/v1/embeddings"
model = "text-embedding"
model_name = "default"
```

The worker embeds queued OCR text in batches, truncating each text to
`max_chars`, and stores the vectors. Search uses the same endpoint to embed the
query only when lexical hits are thin. The endpoint must be plain `http://`
(the built-in client intentionally has no TLS); an optional `api_key` is sent
as a bearer token.

Run it manually with:

```powershell
.\target\release\enrich.exe --config config.toml
```

## HTTP API

All `/api/*` routes require the token, either as `X-LR-Token: <token>` or as
the `lr_token` cookie set by `GET /`. `Host` must be `127.0.0.1`,
`localhost`, or `[::1]` (with or without the port). If an `Origin` header is
present it must be `http://<one of those hosts>:<port>`. Errors are JSON
`{"error": "..."}` with status 400/401/403/404/500.

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/` | Web UI; sets the `lr_token` cookie |
| `GET` | `/app.js`, `/style.css`, `/favicon.svg`, `/favicon.ico` | Static assets (no token; no data) |
| `GET` | `/api/status` | Capture state, counters, worker states, storage/privacy summary |
| `POST` | `/api/pause`, `/api/resume` | Pause/resume capture; returns the new status |
| `GET` | `/api/search` | `q`, `mode=all\|text\|visual`, `from`/`to` (epoch ms) or `day=YYYY-MM-DD`, `app`, `limit` (1-200, default 50) |
| `GET` | `/api/timeline` | `day=YYYY-MM-DD` or `from`/`to` (default today), `app`, `limit` (1-2000, default 500), `offset`; frames ascending |
| `GET` | `/api/days` | Days with frame/image counts, newest first |
| `GET` | `/api/apps` | App names with frame counts |
| `GET` | `/api/frame/:id` | Full OCR text, captions and metadata for one frame |
| `GET` | `/api/frame/:id/image` | Stored WebP (`image/webp`, private one-day cache) |

Example:

```powershell
$tok = Get-Content "$env:LOCALAPPDATA\LeanRecall\token"
curl.exe -H "X-LR-Token: $tok" "http://127.0.0.1:8083/api/search?q=blue%20shoes&mode=all&limit=20"
curl.exe -H "X-LR-Token: $tok" "http://127.0.0.1:8083/api/timeline?day=2026-12-18&limit=100"
```

## Privacy and security

- The server binds `127.0.0.1` only, validates `Host` and `Origin`, sends no
  CORS headers, and rejects API requests without the per-install token.
- The token is created with the OS random source, stored in `<data-dir>/token`,
  compared in constant time, and never embedded in the UI JavaScript.
- Denylisted apps and window titles are checked before capture. Defaults cover
  common password managers and incognito/private windows.
- Capture pauses on idle, on session lock, and when paused manually.
- Model servers and embedding endpoints are expected to be local; the built-in
  HTTP client only supports plain `http://` and does not follow redirects.
- Captions are AI-generated and can be wrong; the UI labels them **AI
  description** and keeps the screenshot one click away.
- Screenshots can contain sensitive content. Use the denylists, retention
  limits and `max_gb` cap, and treat the data directory (and the token) as
  private.

## Benchmarks

### Runtime footprint (`bench/run.ps1`)

Samples the running daemon every few seconds and writes
`t,rss_mb,io_write_mb,vram_mb` plus a summary (median/idle RSS, peak RSS, peak
VRAM, total written MB and GB/hour):

```powershell
.\bench\run.ps1 -ProcName leanrecalld -Minutes 30 -IntervalSeconds 5
.\bench\run.ps1 -Minutes 10 -OutFile .\idle.csv
```

`vram_mb` comes from `nvidia-smi --query-compute-apps=pid,used_memory` and is
empty when no GPU/`nvidia-smi` is available. Compare a baseline run with
`[caption].enabled = false` against normal use: the daemon's idle RSS should
not change when workers are enabled, because they run out-of-process and exit
after draining the queue.

### Caption model comparison (`bench/vlm_compare.py`)

A throwaway harness that starts each candidate server, captions your test
frames, measures latency and server-process RSS, scores caption retrieval with
SQLite FTS5, and writes `results.csv` plus `captions_<name>.json`:

```powershell
pip install psutil requests pillow
Copy-Item bench\models.example.json bench\models.json
Copy-Item bench\testset\queries.example.json bench\testset\queries.json
# put 50-100 redacted screenshots in bench\testset\frames\
python bench\vlm_compare.py
```

Edit `bench\models.json` with the candidate commands and ports. Relative paths
inside `cmd` are resolved from the directory where you run the script. Use
`--testset`, `--models`, `--out-dir`, `--limit` and `--timeout` as needed.
Recall@5/MRR are measured on caption text only; always review ~30 captions per
finalist for hallucinations. GPU memory is not included in RSS - record it
separately with `nvidia-smi` when using `-ngl > 0`.

## Testing

```powershell
cargo test --workspace
```

The suite covers the change gate, capture/WebP encoding, OCR handle behavior,
worker supervision, config/path handling, database and search fusion, retention,
HTTP client framing, token comparison, and the axum router (auth, Host/Origin,
pause/resume, search, timeline, days, apps, frame detail and image responses).
One Windows OCR integration smoke test is `#[ignore]`d by default; run it with:

```powershell
cargo test -p leanrecalld -- --ignored
```

The router tests build an in-memory database and do not touch the screen.

## Troubleshooting

- **`OCR backend = unavailable`** - install an OCR language pack:
  *Settings > Time & Language > Language & region > Add a language* (or
  *Optional features* for the OCR component), then restart the daemon. Setting
  `[ocr].language = "en-US"` selects a specific installed language.
- **No captions / queue stays full** - check `/api/status` (`caption.enabled`,
  `caption.auto_spawn`, `workers.caption.status`, `caption.queue_pending`) and
  `<data-dir>\logs\caption.log`. Common causes: model or mmproj path wrong,
  `llama-server` not on `PATH`, port already in use, server slower than
  `server_start_timeout_s`, or the user not idle long enough.
- **Caption worker exits immediately** - `[caption].enabled = false`, user
  active, on battery with `require_ac = true`, locked session, or hourly cap
  reached. The log states the reason.
- **Visual search returns nothing** - frames are only captioned when the
  caption policy queues them (sparse text, big visual change, imagey app).
  Text-heavy pages are intentionally skipped. Also check that
  `[caption].model_name` matches the stored caption label.
- **Semantic search adds latency** - the query embedding is computed inside the
  request. If the endpoint is slow or down, the clamp keeps it to 5 s; disable
  `[enrich]` or use a fast local endpoint.
- **Port in use** - change `[server].port` or pass `--port`.
- **Database is locked** - do not run two daemons (or a daemon and a worker with
  a different data directory) against the same database.
- **Building fails on an older toolchain** - use Rust 1.76+ as pinned, or a
  newer stable toolchain; the C compiler must match the host toolchain
  (`gcc` for `-gnu`, `cl.exe` for `-msvc`).

## License

MIT OR Apache-2.0.
