# LeanRecall — Implementation Guide

Code below is a **working-shape sketch**: crate APIs (`xcap`, `windows`, `webp`) change between versions, so pin versions and fix compile errors against current docs. Target: Windows 10/11 first.

## 1. Project layout

```
leanrecall/
├─ Cargo.toml                 # workspace
├─ daemon/                    # leanrecalld
│  └─ src/{main,capture,gate,ocr,store,janitor,idle,server}.rs
├─ enrich/                    # optional embedding worker
│  └─ src/main.rs
├─ ui/                        # static HTML/JS (timeline + search)
└─ bench/run.ps1
```

## 2. Dependencies (`daemon/Cargo.toml`)

```toml
[package]
name = "leanrecalld"
version = "0.1.0"
edition = "2021"

[dependencies]
anyhow = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros", "time", "sync"] }
axum = "0.7"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
rusqlite = { version = "0.31", features = ["bundled"] }   # bundled build includes FTS5
image = { version = "0.25", default-features = false, features = ["png"] }
webp = "0.3"
xcap = "0.0.14"                                            # screen capture
blake3 = "1"
directories = "5"
tracing = "0.1"
tracing-subscriber = "0.3"

[target.'cfg(windows)'.dependencies]
windows = { version = "0.58", features = [
  "Media_Ocr", "Graphics_Imaging", "Storage_Streams", "Globalization",
  "Win32_UI_Input_KeyboardAndMouse", "Win32_System_SystemInformation",
  "Win32_UI_WindowsAndMessaging", "Win32_System_Power", "Win32_Foundation",
] }

[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
panic = "abort"
strip = true
```

## 3. Change gate (`gate.rs`)

Downscale to a coarse luma grid; compare per-tile mean luma against the last *kept* frame. Cheap (no allocations beyond one small buffer) and no ML.

```rust
use image::{imageops::FilterType, DynamicImage};

const GW: u32 = 64;
const GH: u32 = 36;
const TILE: u32 = 8; // 8x8 grid cells per tile → 8x4.5; use GW/8 x GH/6 style as you like

pub struct Gate {
    prev: Option<Vec<u8>>,
    pub tile_delta: u8,       // per-tile luma delta that counts as "changed" (e.g. 6)
    pub min_tiles_changed: usize, // e.g. 2
}

impl Gate {
    pub fn new() -> Self { Self { prev: None, tile_delta: 6, min_tiles_changed: 2 } }

    fn signature(img: &DynamicImage) -> Vec<u8> {
        img.resize_exact(GW, GH, FilterType::Triangle).to_luma8().into_raw()
    }

    /// Returns true if the frame is different enough to OCR/store.
    pub fn changed(&mut self, img: &DynamicImage) -> bool {
        let sig = Self::signature(img);
        let changed = match &self.prev {
            None => true,
            Some(p) => {
                let mut tiles = 0usize;
                for ty in (0..GH).step_by(TILE as usize) {
                    for tx in (0..GW).step_by(TILE as usize) {
                        let (mut a, mut b, mut n) = (0u32, 0u32, 0u32);
                        for y in ty..(ty + TILE).min(GH) {
                            for x in tx..(tx + TILE).min(GW) {
                                let i = (y * GW + x) as usize;
                                a += sig[i] as u32;
                                b += p[i] as u32;
                                n += 1;
                            }
                        }
                        if ((a / n) as i32 - (b / n) as i32).unsigned_abs() as u8 >= self.tile_delta {
                            tiles += 1;
                        }
                    }
                }
                tiles >= self.min_tiles_changed
            }
        };
        if changed { self.prev = Some(sig); }
        changed
    }
}
```

Tuning: log `tiles` per frame while using your machine, then pick thresholds that keep a typing-in-terminal change but drop cursor blink/clock ticks. Add a **forced capture** every N minutes so long static sessions still leave a trace.

## 4. OS OCR (`ocr.rs`)

```rust
#![cfg(windows)]
use anyhow::Result;
use windows::{
    Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
};

pub struct Ocr { engine: OcrEngine }

impl Ocr {
    pub fn new() -> Result<Self> {
        Ok(Self { engine: OcrEngine::TryCreateFromUserProfileLanguages()? })
    }

    /// `bgra` is width*height*4 bytes. Note: Windows OCR has a max image dimension
    /// (OcrEngine::MaxImageDimension); downscale or split into regions if larger.
    pub fn recognize(&self, bgra: &[u8], w: i32, h: i32) -> Result<String> {
        let writer = DataWriter::new()?;
        writer.WriteBytes(bgra)?;
        let buf = writer.DetachBuffer()?;
        let bmp = SoftwareBitmap::CreateCopyFromBuffer(&buf, BitmapPixelFormat::Bgra8, w, h)?;
        // Some engine versions want Premultiplied/Ignore alpha; convert if you see errors:
        let bmp = SoftwareBitmap::ConvertWithAlpha(&bmp, BitmapPixelFormat::Bgra8, BitmapAlphaMode::Premultiplied)?;
        let res = self.engine.RecognizeAsync(&bmp)?.get()?;
        Ok(res.Text()?.to_string())
    }
}
```

Run OCR on a **blocking thread** (`tokio::task::spawn_blocking`). Keep the `Ocr` behind a trait (`trait OcrBackend`) so a Tesseract/ONNX backend can be swapped in.

## 5. Storage (`store.rs`)

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS frames (
  id        INTEGER PRIMARY KEY,
  ts        INTEGER NOT NULL,          -- unix ms
  monitor   INTEGER NOT NULL,
  path      TEXT,                      -- NULL if image dropped by retention
  app       TEXT,
  title     TEXT,
  text_hash BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS frames_ts ON frames(ts);

-- Exact-string friendly tokenizer: keep punctuation common in error codes / paths.
CREATE VIRTUAL TABLE IF NOT EXISTS frame_fts USING fts5(
  text, app, title,
  tokenize = "unicode61 remove_diacritics 2 tokenchars '_-.:/\\'"
);

CREATE TABLE IF NOT EXISTS embed_queue (
  frame_id INTEGER PRIMARY KEY,
  state    INTEGER NOT NULL DEFAULT 0   -- 0 pending, 1 done
);
```

Insert path (one transaction per kept frame):

```rust
pub fn insert_frame(db: &rusqlite::Connection, f: &NewFrame, text: &str) -> anyhow::Result<i64> {
    let tx = db.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO frames(ts,monitor,path,app,title,text_hash) VALUES (?,?,?,?,?,?)",
        (f.ts, f.monitor, &f.path, &f.app, &f.title, f.text_hash.as_bytes().as_slice()),
    )?;
    let id = tx.last_insert_rowid();
    tx.execute("INSERT INTO frame_fts(rowid,text,app,title) VALUES (?,?,?,?)", (id, text, &f.app, &f.title))?;
    tx.execute("INSERT INTO embed_queue(frame_id) VALUES (?)", [id])?;
    tx.commit()?;
    Ok(id)
}
```

**Text dedupe:** compute `blake3(text)`. If equal to the last kept frame's hash, **skip the FTS insert**. If the change gate also fired (pixels changed), still store the frame so image-only content (e.g. product photos) can be captioned later (see Section 13). If neither text nor pixels changed meaningfully, skip everything.

**Image writing:** lossy WebP at quality ~60–75, one file per kept frame under `YYYY/MM/DD/`. (Later optimization: segment into short AV1/H.264 clips; more complex, better ratios.)

```rust
fn save_webp(img: &image::RgbaImage, path: &std::path::Path, q: f32) -> anyhow::Result<()> {
    let enc = webp::Encoder::from_rgba(img.as_raw(), img.width(), img.height());
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, &*enc.encode(q))?;
    Ok(())
}
```

## 6. Capture loop + idle/lock gating (`main.rs`, `idle.rs`)

```rust
// idle.rs (windows)
use windows::Win32::{System::SystemInformation::GetTickCount, UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO}};

pub fn idle_ms() -> u32 {
    unsafe {
        let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if GetLastInputInfo(&mut li).as_bool() { GetTickCount().wrapping_sub(li.dwTime) } else { 0 }
    }
}
```

```rust
// main.rs (core loop, simplified)
loop {
    tokio::time::sleep(std::time::Duration::from_secs(cfg.interval_s)).await;

    if idle::idle_ms() > cfg.idle_pause_ms { continue; }   // user away: capture nothing
    if idle::session_locked() { continue; }                // implement via WTS / foreground window check
    let (app, title) = foreground::info();                 // GetForegroundWindow + process name
    if cfg.denylist.matches(&app, &title) { continue; }    // password managers, banking, incognito

    let shot = capture::active_monitor()?;                 // xcap: only the monitor with the foreground window
    let dyn_img = image::DynamicImage::ImageRgba8(shot.clone());

    let force = last_kept.elapsed() > cfg.force_every;
    if !gate.changed(&dyn_img) && !force { continue; }

    let text = tokio::task::spawn_blocking({
        let (ocr, raw, w, h) = (ocr.clone(), bgra_from_rgba(&shot), shot.width() as i32, shot.height() as i32);
        move || ocr.recognize(&raw, w, h)
    }).await??;

    let th = blake3::hash(text.as_bytes());
    let text_same = Some(th) == last_text_hash;            // text-level dedupe
    // NOTE (visual memory): a frame whose *pixels* changed is still kept even if text is the same.
    // Text dedupe only skips the FTS insert, never the frame itself.
    // write webp + insert row
    last_text_hash = Some(th);
    last_kept = std::time::Instant::now();
}
```

Notes:
- `bgra_from_rgba`: swap R and B channels (xcap returns RGBA).
- Capture only the **active monitor** by default; make "all monitors" an option.
- Drop big buffers promptly; keep a single reusable frame buffer to avoid allocator growth. Consider `mimalloc` and check RSS.

## 7. Retention (`janitor.rs`)

Run hourly:
1. Delete image files older than `keep_images_days` (set `frames.path = NULL`), keep text/FTS longer (`keep_text_days`).
2. If total image dir size > `max_gb`, delete oldest first.
3. `PRAGMA wal_checkpoint(TRUNCATE)`; occasionally `VACUUM` (only when idle).

## 8. Search server (`server.rs`)

Bind to `127.0.0.1` only. Endpoints:

| Route | Purpose |
|---|---|
| `GET /api/search?q=...&from=&to=&app=` | FTS5 query, returns id, ts, app, title, snippet |
| `GET /api/frame/:id/image` | Serve WebP |
| `GET /api/timeline?from=&to=` | Frame ids/timestamps for scrubber |
| `POST /api/pause` / `/api/resume` | Manual privacy pause |
| `GET /` | Static UI |

```sql
SELECT f.id, f.ts, f.app, f.title,
       snippet(frame_fts, 0, '<b>', '</b>', '…', 16) AS snip
FROM frame_fts JOIN frames f ON f.id = frame_fts.rowid
WHERE frame_fts MATCH ?1
ORDER BY rank LIMIT 50;
```

For exact error codes, quote the query (`"0x80070005"`) so FTS treats it as a phrase.

Security: random per-install token in a header/cookie, reject non-localhost `Host`, no CORS.

## 9. Optional enrich worker (`enrich/`)

Separate binary launched by the daemon (or Task Scheduler) **only when**: user idle ≥ N min, on AC power, queue non-empty.

- Load a small quantized embedding model via `ort` (ONNX Runtime) — e.g. a MiniLM-class model. *Model choice is a design decision; verify license and quality yourself.*
- Pull batches from `embed_queue`, chunk text, embed, store vectors (`sqlite-vec` extension or a plain `BLOB` column + brute-force cosine for <~200k chunks).
- Exit when the queue is empty → model memory is freed by process exit.
- Search fallback: if FTS returns < k results, embed the query (spawn worker in "query" mode or keep a tiny on-demand server that unloads after e.g. 2 min idle) and rerank.

## 10. Benchmark script (`bench/run.ps1`)

```powershell
param([string]$ProcName = "leanrecalld", [int]$Minutes = 30)
$out = "bench_$ProcName.csv"
"t,rss_mb,io_write_mb,vram_mb" | Out-File $out
$start = Get-Date
$p0 = Get-Process $ProcName
$io0 = (Get-CimInstance Win32_Process -Filter "ProcessId=$($p0.Id)").WriteTransferCount
while (((Get-Date) - $start).TotalMinutes -lt $Minutes) {
  $p  = Get-Process $ProcName
  $io = (Get-CimInstance Win32_Process -Filter "ProcessId=$($p.Id)").WriteTransferCount
  $vram = (nvidia-smi --query-compute-apps=pid,used_memory --format=csv,noheader,nounits |
           Where-Object { $_ -like "$($p.Id),*" } | ForEach-Object { ($_ -split ",")[1].Trim() } | Select-Object -First 1)
  if (-not $vram) { $vram = 0 }
  "{0:N0},{1:N1},{2:N1},{3}" -f ((Get-Date)-$start).TotalSeconds, ($p.WorkingSet64/1MB), (($io-$io0)/1MB), $vram |
    Add-Content $out
  Start-Sleep -Seconds 5
}
```

Run it against OpenRecall's Python process (e.g. `-ProcName python`; confirm you're sampling the right PID, and include any child processes) and against `leanrecalld`, with the **same scripted workload**. Compute: idle RSS (last 5 min median), peak VRAM (max), GB/hour (= final io_write_mb / 1024 × 60/Minutes). Also record disk growth of the data directory, since process IO counters can miss memory-mapped writes.

## 11. Testing checklist

- [ ] Gate drops ≥80% of frames in a coding/reading session; keeps terminal output changes.
- [ ] Text-dedupe prevents duplicate rows on static pages.
- [ ] FTS finds `0x80070005`, `C:\path\file.rs`, `ERR_CONNECTION_REFUSED`.
- [ ] No capture while locked / idle / denylisted app focused.
- [ ] Daemon VRAM = 0; enrich worker exits and frees memory.
- [ ] Server unreachable from other machines (`netstat`, firewall check).
- [ ] Retention actually shrinks disk.
- [ ] 24h soak: RSS flat (no leak).

## 12. Build order (suggested)

1. `capture` + `store` + `webp` (no gate, no OCR) → verify pipeline.
2. Add `gate`, log tile counts, tune.
3. Add `ocr`, FTS, text-dedupe.
4. Add `server` + minimal UI.
5. Add idle/lock/denylist, then `janitor`.
6. Run benchmarks vs OpenRecall; only then consider the enrich worker.

---

# Part 2 — Visual memory (small-VLM captions)

> Model names, flags and endpoints below reflect common usage at time of writing. **Verify against current docs** for the runtime and model you pick; both move quickly.

## 13. Schema additions

```sql
-- frames table gets two cheap columns for caption triage
ALTER TABLE frames ADD COLUMN text_len INTEGER NOT NULL DEFAULT 0;
ALTER TABLE frames ADD COLUMN tiles_changed INTEGER NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS caption_queue (
  frame_id INTEGER PRIMARY KEY,
  priority INTEGER NOT NULL DEFAULT 0,   -- higher = sooner
  state    INTEGER NOT NULL DEFAULT 0,   -- 0 pending, 1 done, 2 failed/skipped
  tries    INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS captions (
  frame_id INTEGER NOT NULL,
  model    TEXT    NOT NULL,
  caption  TEXT    NOT NULL,
  ts       INTEGER NOT NULL,
  PRIMARY KEY (frame_id, model)
);

CREATE VIRTUAL TABLE IF NOT EXISTS caption_fts USING fts5(
  caption,
  tokenize = "unicode61 remove_diacritics 2"
);
```

## 14. Deciding what to caption (daemon side)

Run this when a frame is stored; it is a few integer comparisons, no ML.

```rust
pub struct CaptionPolicy {
    pub sparse_text_chars: usize,   // e.g. 80
    pub big_change_tiles: usize,    // e.g. 12 of ~48 tiles
    pub imagey_apps: Vec<String>,   // e.g. ["chrome.exe","msedge.exe","firefox.exe","photos"]
}

pub fn caption_priority(p: &CaptionPolicy, text_len: usize, tiles: usize, app: &str, title: &str) -> Option<i32> {
    let sparse = text_len < p.sparse_text_chars;
    let big = tiles >= p.big_change_tiles;
    let imagey = p.imagey_apps.iter().any(|a| app.eq_ignore_ascii_case(a));
    match (sparse, big, imagey) {
        (true, _, true)  => Some(3),   // browser frame with little text: likely a photo/product
        (true, true, _)  => Some(2),
        (_, true, true)  => Some(1),
        _                => None,      // text-heavy pages: OCR is enough
    }
}
```

Insert into `caption_queue` when `Some(priority)` is returned. Enforce a **max captions/hour** in the worker, not the daemon.

## 15. Caption worker (`caption/`)

A separate binary. It starts a local inference server for a quantized VLM, drains the queue while conditions allow, then **shuts the server down and exits**.

### 15.1 Runtime choice
Use a runtime that exposes an **OpenAI-compatible HTTP API** so models are swappable by config. llama.cpp's `llama-server` supports multimodal models (GGUF weights plus a separate vision projector file, commonly passed as `--mmproj`) and a `/v1/chat/completions` endpoint accepting images as base64 data URIs. Confirm the exact flags for your build.

`config.toml`:

```toml
[caption]
server_cmd   = "llama-server"
model_path   = "models/<vlm>.gguf"
mmproj_path  = "models/<vlm>-mmproj.gguf"
port         = 8089
n_gpu_layers = 0          # 0 = CPU only; raise to use GPU during idle batches
ctx          = 2048
max_per_hour = 120
max_image_px = 768        # downscale long side before sending (fewer visual tokens = faster)
idle_min_ms  = 120000     # require 2 min of user inactivity
require_ac   = true
prompt = "Describe the main objects, colors and scene in this screenshot in one or two factual sentences. Do not guess brand names or text you cannot clearly see."
```

### 15.2 Gating conditions

```rust
// Run only while: idle long enough, on AC power, not locked, under hourly cap.
fn may_run(cfg: &Cfg, captioned_this_hour: u32) -> bool {
    idle::idle_ms() >= cfg.idle_min_ms
        && (!cfg.require_ac || power::on_ac())      // GetSystemPowerStatus
        && !idle::session_locked()
        && captioned_this_hour < cfg.max_per_hour
}
```

Abort the current batch **immediately** when the user becomes active (check between frames), and set the worker's process priority to below-normal.

### 15.3 Worker loop (sketch)

```rust
// caption/src/main.rs  (deps: anyhow, rusqlite(bundled), reqwest(blocking,json), base64, image, serde_json)
fn main() -> anyhow::Result<()> {
    let cfg = load_cfg()?;
    let db = rusqlite::Connection::open(&cfg.db_path)?;
    let pending: i64 = db.query_row("SELECT COUNT(*) FROM caption_queue WHERE state=0", [], |r| r.get(0))?;
    if pending == 0 { return Ok(()); }

    let mut server = std::process::Command::new(&cfg.server_cmd)
        .args(["-m", &cfg.model_path, "--mmproj", &cfg.mmproj_path,
               "--port", &cfg.port.to_string(), "-c", &cfg.ctx.to_string(),
               "-ngl", &cfg.n_gpu_layers.to_string()])
        .spawn()?;
    wait_until_healthy(cfg.port)?;                       // poll GET /health

    let mut done = 0u32;
    while may_run(&cfg, done) {
        let Some((frame_id, path)) = next_job(&db)? else { break };
        match caption_one(&cfg, &path) {
            Ok(text) => save_caption(&db, frame_id, &cfg.model_name, &text)?,
            Err(_)   => mark_failed(&db, frame_id)?,
        }
        done += 1;
    }
    let _ = server.kill();                               // frees RAM/VRAM
    Ok(())
}

fn caption_one(cfg: &Cfg, path: &str) -> anyhow::Result<String> {
    use base64::Engine;
    let img = image::open(path)?;
    let img = shrink_long_side(img, cfg.max_image_px);   // reduce visual tokens
    let mut jpg = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut jpg), image::ImageFormat::Jpeg)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);

    let body = serde_json::json!({
      "messages": [{
        "role": "user",
        "content": [
          {"type": "text", "text": cfg.prompt},
          {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}
        ]
      }],
      "max_tokens": 80,
      "temperature": 0.1
    });
    let r: serde_json::Value = reqwest::blocking::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", cfg.port))
        .json(&body).send()?.error_for_status()?.json()?;
    Ok(r["choices"][0]["message"]["content"].as_str().unwrap_or("").trim().to_string())
}

fn save_caption(db: &rusqlite::Connection, id: i64, model: &str, text: &str) -> anyhow::Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute("INSERT OR REPLACE INTO captions(frame_id,model,caption,ts) VALUES (?,?,?,strftime('%s','now')*1000)", (id, model, text))?;
    tx.execute("DELETE FROM caption_fts WHERE rowid = ?", [id])?;
    tx.execute("INSERT INTO caption_fts(rowid,caption) VALUES (?,?)", (id, text))?;
    tx.execute("UPDATE caption_queue SET state=1 WHERE frame_id=?", [id])?;
    tx.commit()?;
    Ok(())
}
```

Notes:
- Only `captions` rows for the **currently selected model** should be searched; keep old ones if you want to compare/re-run later.
- Launch from the daemon on a timer (spawn only if the queue is non-empty and `may_run` is true), or via Task Scheduler.
- If the model server fails to start, back off exponentially; don't loop.

## 16. Hybrid search

Search OCR text and captions, then merge. Simple reciprocal-rank fusion is enough:

```sql
-- OCR hits
SELECT f.id, 'ocr' AS src, bm25(frame_fts) AS score
FROM frame_fts JOIN frames f ON f.id = frame_fts.rowid
WHERE frame_fts MATCH :q
ORDER BY score LIMIT 100;

-- Caption hits
SELECT f.id, 'cap' AS src, bm25(caption_fts) AS score
FROM caption_fts JOIN frames f ON f.id = caption_fts.rowid
WHERE caption_fts MATCH :q
ORDER BY score LIMIT 100;
```

```rust
// Merge in Rust: RRF with k=60. Each list contributes 1/(k+rank).
fn rrf(lists: &[Vec<i64>]) -> Vec<(i64, f64)> {
    use std::collections::HashMap;
    let mut s: HashMap<i64, f64> = HashMap::new();
    for l in lists { for (i, id) in l.iter().enumerate() { *s.entry(*id).or_default() += 1.0 / (60.0 + i as f64 + 1.0); } }
    let mut v: Vec<_> = s.into_iter().collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    v
}
```

**Query expansion tip:** captions use natural phrasing, so convert a query like `blue shoes` into an OR/NEAR-friendly FTS expression (`blue OR shoes` as fallback when the AND query returns few results), and consider simple synonym lists (`sneakers`, `trainers`). Show results with the thumbnail and an "AI description" badge.

API addition: `GET /api/search` gains `mode=text|visual|all` (default `all`).

## 17. Optional: image embeddings for fuzzy visual search

Add only after captions work and only if recall is lacking.

- Use a CLIP/SigLIP-style image+text encoder via ONNX Runtime in the same worker (or a second pass), one vector per frame (and optionally per crop).
- Store in `sqlite-vec` or a `BLOB` column with brute-force cosine (fine up to roughly 100–200k vectors).
- Query: embed the text query with the text tower (the worker in "query mode" with a short idle-unload timer), score by cosine, fuse with FTS via RRF.
- Check the model license and measure RAM/latency on your hardware first.

## 18. Model comparison harness (`bench/vlm_compare.py`)

A throwaway tool (not shipped) to choose a model on **your** screenshots. It starts each candidate's server one at a time, captions the test frames, records latency and server memory, then scores caption-based retrieval against your labeled queries.

### 18.1 Inputs

`bench/testset/frames/` — 50–100 screenshots (use real captured frames; redact anything private).

`bench/testset/queries.json`:

```json
[
  {"q": "blue shoes",            "expect": ["frame_017.webp"]},
  {"q": "bar chart red and blue","expect": ["frame_042.webp", "frame_043.webp"]},
  {"q": "photo of a mountain lake","expect": ["frame_005.webp"]}
]
```

`bench/models.json` (edit to the candidates you picked; paths are examples):

```json
[
  {"name": "candidate-a", "cmd": ["llama-server","-m","models/a.gguf","--mmproj","models/a-mmproj.gguf","--port","8090","-ngl","0"], "port": 8090},
  {"name": "candidate-b", "cmd": ["llama-server","-m","models/b.gguf","--mmproj","models/b-mmproj.gguf","--port","8090","-ngl","0"], "port": 8090}
]
```

### 18.2 Script

```python
#!/usr/bin/env python3
"""Compare small VLMs as screenshot captioners: latency, memory, retrieval recall."""
import base64, csv, io, json, pathlib, sqlite3, statistics, subprocess, sys, time
import psutil, requests
from PIL import Image

ROOT = pathlib.Path(__file__).parent
FRAMES = sorted((ROOT / "testset" / "frames").glob("*.*"))
QUERIES = json.loads((ROOT / "testset" / "queries.json").read_text())
MODELS = json.loads((ROOT / "models.json").read_text())
PROMPT = ("Describe the main objects, colors and scene in this screenshot in one or two "
          "factual sentences. Do not guess brand names or text you cannot clearly see.")
MAX_PX = 768

def to_data_uri(path):
    im = Image.open(path).convert("RGB")
    im.thumbnail((MAX_PX, MAX_PX))
    buf = io.BytesIO(); im.save(buf, "JPEG", quality=85)
    return "data:image/jpeg;base64," + base64.b64encode(buf.getvalue()).decode()

def wait_ready(port, timeout=180):
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            if requests.get(f"http://127.0.0.1:{port}/health", timeout=2).ok: return
        except requests.RequestException: pass
        time.sleep(1)
    raise RuntimeError("server did not become ready")

def tree_rss_mb(proc):
    p = psutil.Process(proc.pid)
    procs = [p] + p.children(recursive=True)
    return sum(x.memory_info().rss for x in procs if x.is_running()) / 1e6

def caption(port, uri):
    body = {"messages": [{"role": "user", "content": [
                {"type": "text", "text": PROMPT},
                {"type": "image_url", "image_url": {"url": uri}}]}],
            "max_tokens": 80, "temperature": 0.1}
    r = requests.post(f"http://127.0.0.1:{port}/v1/chat/completions", json=body, timeout=300)
    r.raise_for_status()
    return r.json()["choices"][0]["message"]["content"].strip()

def retrieval_scores(captions):
    db = sqlite3.connect(":memory:")
    db.execute("CREATE VIRTUAL TABLE c USING fts5(name UNINDEXED, caption)")
    db.executemany("INSERT INTO c VALUES (?,?)", captions.items())
    hits5, rr = 0, []
    for item in QUERIES:
        terms = " OR ".join(w for w in item["q"].replace('"', " ").split() if w)
        rows = [r[0] for r in db.execute(
            "SELECT name FROM c WHERE c MATCH ? ORDER BY rank LIMIT 5", (terms,))]
        ranks = [i + 1 for i, n in enumerate(rows) if n in item["expect"]]
        hits5 += 1 if ranks else 0
        rr.append(1 / ranks[0] if ranks else 0)
    n = len(QUERIES)
    return hits5 / n, sum(rr) / n

def main():
    out_rows = []
    for m in MODELS:
        print(f"== {m['name']}")
        proc = subprocess.Popen(m["cmd"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_ready(m["port"])
            idle_mb = tree_rss_mb(proc)
            lat, peak, caps = [], idle_mb, {}
            for f in FRAMES:
                t0 = time.time()
                caps[f.name] = caption(m["port"], to_data_uri(f))
                lat.append(time.time() - t0)
                peak = max(peak, tree_rss_mb(proc))
            r5, mrr = retrieval_scores(caps)
            (ROOT / f"captions_{m['name']}.json").write_text(json.dumps(caps, indent=2))
            out_rows.append({
                "model": m["name"], "frames": len(FRAMES),
                "median_s": round(statistics.median(lat), 2),
                "p95_s": round(sorted(lat)[int(0.95 * (len(lat) - 1))], 2),
                "idle_rss_mb": round(idle_mb), "peak_rss_mb": round(peak),
                "recall@5": round(r5, 3), "mrr": round(mrr, 3)})
        finally:
            proc.terminate()
            try: proc.wait(30)
            except subprocess.TimeoutExpired: proc.kill()
    with open(ROOT / "results.csv", "w", newline="") as fh:
        w = csv.DictWriter(fh, fieldnames=list(out_rows[0])); w.writeheader(); w.writerows(out_rows)
    print(open(ROOT / "results.csv").read())

if __name__ == "__main__":
    main()
```

Install: `pip install psutil requests pillow`.

### 18.3 What to do with the results
1. Read `results.csv`: choose the smallest model that clears your pre-set Recall@5 target with acceptable median latency and RSS.
2. **Manually review ~30 captions per finalist** (`captions_<name>.json`) for hallucinations and for blind spots (small objects, dark mode, charts).
3. For GPU numbers, rerun with `-ngl` > 0 and record VRAM separately (`nvidia-smi --query-compute-apps=pid,used_memory --format=csv`), since psutil only sees system RAM.
4. Record hardware, runtime build/version, quantization, image size used, and prompt with the results. These all change the outcome.
5. Re-run the harness when you try a new model or a new quantization; it takes minutes.

## 19. Testing checklist (visual memory)

- [ ] Image-only frame (shoes photo, no text) is kept, queued, captioned, and findable via `blue shoes`.
- [ ] Text-heavy pages are **not** queued (check queue size after a docs-reading session).
- [ ] Hourly cap and idle/AC gating respected; worker stops within a few seconds of user activity.
- [ ] After the worker exits, daemon RSS/VRAM unchanged from baseline; no leftover model server process.
- [ ] Captions labeled "AI description" in UI; screenshot always one click away.
- [ ] Denylisted apps are never captioned; caption of a locked/hidden window never happens.
- [ ] Hybrid search returns OCR hits and caption hits merged, with sensible order.
- [ ] Re-running with a different model does not corrupt or duplicate FTS rows.

## 20. Build order (visual memory)

1. Add schema + `text_len`/`tiles_changed` recording in the daemon; apply the revised dedupe rule.
2. Add `caption_priority` and fill `caption_queue`; inspect which frames get queued for a day.
3. Build the harness (Section 18) and **pick a model first**.
4. Build the worker with that model; add gating and hourly cap.
5. Add hybrid search + UI badge.
6. Re-run the main benchmark (idle RSS / peak VRAM / GB/hour) with the worker active to confirm the daemon footprint did not regress; report worker cost separately.
7. Only then consider image embeddings (Section 17).
