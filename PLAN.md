# LeanRecall: Low-Footprint Screen History (Rust) — Plan

> **Scope note.** This plan treats OpenRecall (`openrecall/openrecall`, AGPL-3.0, Python, localhost:8082) as the *baseline to benchmark against*. Its exact internal dependencies and DB/model bindings are not verified here, so every swap below is a **design choice**, not a claim about upstream `main`. Verify the baseline by reading its `requirements`/`pyproject` before publishing numbers.
>
> **Licensing.** If you reuse any OpenRecall code, your derivative is AGPL-3.0. A clean-room Rust rewrite that only copies *ideas* is not bound by it. Decide early.

## 1. Goal

A screen-history tool whose steady-state cost is near zero: tiny idle RAM, **no resident GPU use**, minimal disk writes, while still supporting exact-string search (error codes, commands) and optional semantic search.

## 2. Why the Python baseline is heavy

| Cause | Effect |
|---|---|
| Resident Python + ML runtime (PyTorch/ONNX etc.) | Weights and allocator pools stay in RAM/VRAM 24/7 |
| Blind timer capture of all monitors | Constant work on near-identical frames |
| OCR + embedding on every frame, eagerly | Continuous CPU/GPU load for queries you may never run |
| Full-size PNG storage | High GB/hour written |

## 3. Design principles

1. **Do nothing when nothing changed** (change-gated capture).
2. **Use the OS for heavy lifting** (Windows built-in OCR, no model in VRAM).
3. **Index text now, embed later (or never).** FTS5 first; vectors are optional and batched.
4. **Compress and expire.** Dedupe frames, lossy WebP, retention policy.
5. **Load models on demand, unload on idle.**

## 4. Architecture

```
┌────────────── leanrecalld (Rust, always on, ~10–30 MB target) ──────────────┐
│ Idle/lock gate → Capture (active monitor) → Tile diff / pHash gate          │
│      → OS OCR (Windows.Media.Ocr) → text-hash dedupe                        │
│      → SQLite (WAL) : frames, FTS5 text, embed_queue                        │
│      → WebP writer (only for kept frames)                                   │
│ Retention janitor (age / size cap)                                          │
└────────────────────────────────────────────────────────────────────────────┘
        │ localhost only                         ▲ idle + AC power only
        ▼                                        │
 axum HTTP + static UI (timeline, FTS search)   leanrecall-enrich (separate process, optional)
                                                 quantized embedding model, exits when queue empty
```

- **Two processes** so the ML runtime is never resident in the daemon.
- UI is served by the daemon (or a Tauri shell later); queries hit FTS5 first, vectors only as fallback/rerank.

## 5. Phases and milestones

| Phase | Deliverable | Exit criteria |
|---|---|---|
| 0 | Baseline harness + OpenRecall measurements | 30-min scripted workload; 3 metrics recorded |
| 1 | Capture + change gate + WebP | Skips ≥80% of frames on a reading/coding workload |
| 2 | OS OCR + SQLite FTS5 | Exact-string search returns in <50 ms on 100k frames |
| 3 | Web UI (timeline + search) | Usable daily |
| 4 | Retention, encryption-at-rest option, idle/lock gating | Disk cap enforced; paused on lock |
| 5 | Optional enrich worker (embeddings) | Zero GPU use unless worker is running |
| 5b | Visual memory: small-VLM captions (+ optional image embeddings) | "blue shoes" style queries find the right frame; daemon still loads no model |
| 6 | Benchmark + video | Reproducible script, published numbers |

## 6. Benchmark methodology (for the video)

Same machine, same 30-minute scripted scenario (coding in an editor, reading docs in a browser, 5 min idle, a few tab switches).

| Metric | How | Tool |
|---|---|---|
| Idle RSS (MB) | Working set after 5 idle min | `Get-Process` / Process Explorer |
| Peak VRAM (MB) | Max over run | `nvidia-smi --query-gpu=memory.used -l 1` (or Task Manager GPU memory) |
| GB/hour written | Process IO write bytes delta | `Get-Process … IO` / perf counters |
| Bonus: avg CPU %, search latency, DB size/hour | | |

Report medians of ≥3 runs; disclose hardware, monitor count/resolution, OCR language, and baseline commit hash. Report **search quality tradeoffs honestly** (FTS vs semantic).

## 7. Risks

| Risk | Mitigation |
|---|---|
| Windows OCR accuracy < neural OCR on odd fonts/dark themes | Make OCR backend a trait; optional Tesseract/ONNX fallback |
| Change gate misses small but important changes (a terminal line) | Tile-based diff, tune threshold; low-frequency forced capture |
| Privacy (passwords, banking) | App/title denylist, pause hotkey, incognito-window detection, encrypted DB, localhost-bound server |
| Windows-only OCR | Abstract `Ocr` trait; macOS Vision / Linux Tesseract later |
| AGPL contamination | Clean-room or accept AGPL |

## 8. Non-goals (v1)

Cloud sync, multi-user, audio capture, LLM chat (can be added via the enrich worker later), pixel-perfect visual recall ("the exact shade/model I saw").

## 9. Success targets (hypotheses to validate, not promises)

- Idle RSS: tens of MB vs hundreds–thousands for Python+ML.
- Peak VRAM: ~0 in daemon.
- Disk writes: order-of-magnitude lower than PNG-per-interval.

## 10. Visual memory (Phase 5b)

### 10.1 Problem
The OCR-first pipeline finds nothing for image-only content (e.g. a shopping page showing blue shoes with no text). Surrounding text (title, URL) helps only partially. We need searchable descriptions of what is *in* the image.

### 10.2 Approach
Run a **small vision-language model (VLM)** in the separate worker process, **only when idle and on AC power**, to generate short captions. Captions are indexed in FTS5 so visual search becomes ordinary text search ("blue shoes").

| Option | Role | Cost | Notes |
|---|---|---|---|
| Quantized small VLM captions (~0.2B–2B params) | Primary | Seconds/image on CPU, faster on GPU; loaded only during batches | Explainable, exact-text searchable |
| CLIP/SigLIP-style image embeddings | Optional fuzzy layer | Cheap per image; ~2 KB/vector | Good for "red couch"-style queries; add after captions work |
| OCR | Still primary for text | Near zero | Captioners describe text poorly |

### 10.3 Candidate models (to be tested, not pre-selected)
Small VLMs in the sub-5B class include the Qwen3.5 0.8B/2B sizes, Gemma 4 E2B/E4B, PaliGemma 2, LFM2-VL (450M/1.6B), and ~460M edge models such as VisionPsy-Nano; SmolVLM, Moondream and Florence-2 are other commonly used small captioners. Model lineups, quantized-format availability (GGUF/ONNX) and **licenses change**; verify each before adopting. Choose by measured results on *your* screenshots (Section 10.6), not by leaderboard.

### 10.4 Which frames get captioned
Captioning every frame defeats the footprint goals. Enqueue a frame only if:
- it passed the change gate **and** OCR text is sparse (e.g. < N characters), **or**
- the visual change is large (many tiles changed) even if text exists, **or**
- app/domain hint suggests imagery (browser on shopping/media/design sites; configurable).
Cap captions per hour (default e.g. 120) and prioritize newest frames.

### 10.5 Design changes this forces
1. **Dedupe rule changes:** a frame is kept if *text OR pixels* changed meaningfully. Text-hash dedupe may only skip the FTS insert, not the frame itself.
2. **New queue + table:** `caption_queue`, `captions`, `caption_fts`.
3. **Hybrid search:** query FTS on OCR text and captions, merge ranks; optional vector fallback.
4. **Frame-level crops (later):** caption/embed a few tiles for busy pages where small objects get lost.
5. **Trust labeling:** UI marks captions as "AI description" and always links the original screenshot, because small VLMs miss details and sometimes invent them.

### 10.6 Model evaluation plan
Build a small private test set: 50–100 of your own frames (shopping pages, dashboards, photos, charts, dark-mode apps, mixed text/image) plus 30–50 natural queries with the expected frame(s), e.g. "blue shoes", "graph with red line", "the invoice with the logo".

| Metric | Why |
|---|---|
| Recall@5 / MRR of queries over caption FTS | Does it actually find the frame? |
| Seconds per frame (CPU and GPU) | Idle-batch feasibility |
| Peak RAM/VRAM of the model server | Footprint goal |
| Hallucination rate (manual spot check, 30 captions) | Trust |
| License fit | Can you ship it? |

Pick the smallest model that meets a recall target you set in advance (e.g. Recall@5 ≥ 0.7 on visual queries).

### 10.7 Risks specific to this phase
| Risk | Mitigation |
|---|---|
| Hallucinated captions pollute search | Show as AI text; keep screenshot link; prefer short factual prompts |
| Sensitive content gets described into searchable text | Same denylist as capture; encrypted DB; option to disable captions per app |
| Captioner starves the user's GPU/CPU | Idle + AC gating, process priority below normal, hourly caps, kill on user activity |
| Model/format churn | Worker talks to a local OpenAI-compatible endpoint; swapping models is a config change |
| Blue-shoes-in-a-corner misses | Optional crop/tile captioning in a later iteration |

### 10.8 Milestone exit criteria
- Visual-query Recall@5 meets the pre-set target on the private test set.
- Daemon RSS and VRAM unchanged vs. before this phase; worker exits and frees memory when the queue is empty.
- Disk growth from captions/vectors reported in the benchmark (small, but measure it).
