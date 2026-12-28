//! Screen OCR on a dedicated COM/STA-friendly worker thread.
//!
//! On Windows this uses the built-in `Windows.Media.Ocr` engine, trying the
//! configured BCP-47 language first (if any) and falling back to the user's
//! profile languages. Every other backend, or a failed initialisation, leaves
//! the daemon fully functional with image capture only (`ocr_backend = "none"`).

use image::RgbaImage;
use leanrecall_core::config::OcrConfig;
use std::sync::mpsc::{self, Receiver, SyncSender};

struct OcrJob {
    bgra: Vec<u8>,
    w: u32,
    h: u32,
    reply: SyncSender<Result<String, String>>,
}

pub struct OcrHandle {
    tx: Option<SyncSender<OcrJob>>,
    init_rx: Option<Receiver<Result<(), String>>>,
    backend: String,
}

fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
        out.push(px[3]);
    }
    out
}

impl OcrHandle {
    /// Start the OCR thread. Never fails; init errors are reported by
    /// [`OcrHandle::wait_init`].
    pub fn spawn(cfg: &OcrConfig) -> Self {
        let backend = cfg.backend.trim().to_ascii_lowercase();
        if !cfg.enabled || backend.is_empty() || backend == "none" {
            return Self {
                tx: None,
                init_rx: None,
                backend: "none".to_string(),
            };
        }
        if backend != "windows" {
            tracing::warn!(backend = %cfg.backend, "unsupported OCR backend; OCR disabled");
            return Self {
                tx: None,
                init_rx: None,
                backend: "none".to_string(),
            };
        }

        let (job_tx, job_rx) = mpsc::sync_channel::<OcrJob>(1);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let language = cfg.language.trim().to_string();
        let spawned = std::thread::Builder::new()
            .name("leanrecall-ocr".into())
            .spawn(move || worker_main(language, job_rx, init_tx));
        match spawned {
            Ok(_join) => Self {
                tx: Some(job_tx),
                init_rx: Some(init_rx),
                backend: "windows".to_string(),
            },
            Err(e) => {
                tracing::error!(error = %e, "failed to start OCR thread");
                Self {
                    tx: None,
                    init_rx: None,
                    backend: "none".to_string(),
                }
            }
        }
    }

    /// Backend label for status: `windows`, `none`, or `unavailable`.
    pub fn backend(&self) -> &str {
        &self.backend
    }

    /// Wait for engine initialisation. Returns the reason on failure.
    pub fn wait_init(&mut self) -> Result<(), String> {
        if let Some(rx) = self.init_rx.take() {
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "Windows OCR initialisation failed; continuing without OCR");
                    self.backend = "unavailable".to_string();
                    Err(e)
                }
                Err(_) => {
                    self.backend = "unavailable".to_string();
                    Err("OCR engine initialisation timed out".to_string())
                }
            }
        } else {
            Ok(())
        }
    }

    /// True when an OCR engine is configured (it may still be initialising).
    #[cfg(test)]
    pub fn is_configured(&self) -> bool {
        self.tx.is_some()
    }

    /// Run OCR on an RGBA screenshot. Blocking; must not be called from the
    /// async server runtime.
    pub fn recognize(&self, image: &RgbaImage) -> Result<String, String> {
        let Some(tx) = &self.tx else {
            return Ok(String::new());
        };
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 {
            return Ok(String::new());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<String, String>>(1);
        let job = OcrJob {
            bgra: rgba_to_bgra(image.as_raw()),
            w,
            h,
            reply: reply_tx,
        };
        if tx.send(job).is_err() {
            return Err("OCR thread is not running".to_string());
        }
        match reply_rx.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(res) => res,
            Err(_) => Err("OCR request timed out".to_string()),
        }
    }
}

fn worker_main(
    language: String,
    job_rx: Receiver<OcrJob>,
    init_tx: SyncSender<Result<(), String>>,
) {
    #[cfg(windows)]
    {
        windows_impl::run(language, job_rx, init_tx);
    }
    #[cfg(not(windows))]
    {
        let _ = (language, job_rx);
        let _ = init_tx.send(Err("Windows OCR is only available on Windows".to_string()));
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::OcrJob;
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use std::sync::mpsc::{Receiver, SyncSender};

    pub fn run(
        language: String,
        job_rx: Receiver<OcrJob>,
        init_tx: SyncSender<Result<(), String>>,
    ) {
        let co_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().is_ok() };

        let engine = match create_engine(&language) {
            Ok(engine) => engine,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                if co_initialized {
                    unsafe { CoUninitialize() };
                }
                return;
            }
        };
        let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(64);
        let _ = init_tx.send(Ok(()));

        while let Ok(job) = job_rx.recv() {
            let res = recognize_job(&engine, job.bgra, job.w, job.h, max_dim);
            let _ = job.reply.send(res);
        }
        if co_initialized {
            unsafe { CoUninitialize() };
        }
    }

    fn create_engine(language: &str) -> Result<OcrEngine, String> {
        if !language.is_empty() {
            let tag = HSTRING::from(language);
            match Language::CreateLanguage(&tag) {
                Ok(lang) => match OcrEngine::TryCreateFromLanguage(&lang) {
                    Ok(engine) => return Ok(engine),
                    Err(e) => {
                        tracing::warn!(language, error = %e, "OCR language unavailable; trying user profile languages");
                    }
                },
                Err(e) => {
                    tracing::warn!(language, error = %e, "invalid OCR language tag; trying user profile languages");
                }
            }
        }
        OcrEngine::TryCreateFromUserProfileLanguages()
            .map_err(|e| format!("Windows OCR engine unavailable: {e}"))
    }

    fn recognize_job(
        engine: &OcrEngine,
        bgra: Vec<u8>,
        w: u32,
        h: u32,
        max_dim: u32,
    ) -> Result<String, String> {
        let (bgra, w, h) = if w > max_dim || h > max_dim {
            downscale(bgra, w, h, max_dim)?
        } else {
            (bgra, w, h)
        };
        let writer = DataWriter::new().map_err(|e| e.to_string())?;
        writer.WriteBytes(&bgra).map_err(|e| e.to_string())?;
        let buf = writer.DetachBuffer().map_err(|e| e.to_string())?;
        let bmp = SoftwareBitmap::CreateCopyFromBuffer(
            &buf,
            BitmapPixelFormat::Bgra8,
            w as i32,
            h as i32,
        )
        .map_err(|e| e.to_string())?;
        let bmp = match SoftwareBitmap::ConvertWithAlpha(
            &bmp,
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
        ) {
            Ok(converted) => converted,
            Err(_) => bmp,
        };
        let result = engine
            .RecognizeAsync(&bmp)
            .map_err(|e| e.to_string())?
            .get()
            .map_err(|e| e.to_string())?;

        let lines = match result.Lines() {
            Ok(lines) => lines,
            Err(_) => return Ok(result.Text().map(|t| t.to_string_lossy()).unwrap_or_default()),
        };
        let mut parts: Vec<String> = Vec::new();
        for line in lines {
            if let Ok(text) = line.Text() {
                let s = text.to_string_lossy();
                let t = s.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
        }
        if parts.is_empty() {
            Ok(result.Text().map(|t| t.to_string_lossy()).unwrap_or_default())
        } else {
            Ok(parts.join("\n"))
        }
    }

    fn downscale(bgra: Vec<u8>, w: u32, h: u32, max_dim: u32) -> Result<(Vec<u8>, u32, u32), String> {
        let rgba = image::RgbaImage::from_raw(w, h, bgra)
            .ok_or_else(|| "invalid OCR frame buffer".to_string())?;
        let scale = (max_dim as f64 / w.max(h) as f64).min(1.0);
        let nw = ((w as f64 * scale).floor() as u32).max(1);
        let nh = ((h as f64 * scale).floor() as u32).max(1);
        let resized = image::imageops::resize(&rgba, nw, nh, image::imageops::FilterType::Triangle);
        Ok((super::rgba_to_bgra(resized.as_raw()), nw, nh))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_bgra_swaps_red_and_blue() {
        let bgra = rgba_to_bgra(&[1, 2, 3, 255, 10, 20, 30, 128]);
        assert_eq!(bgra, vec![3, 2, 1, 255, 30, 20, 10, 128]);
    }

    #[test]
    fn disabled_backend_returns_empty_text() {
        let cfg = OcrConfig {
            enabled: false,
            backend: "windows".into(),
            language: String::new(),
        };
        let mut ocr = OcrHandle::spawn(&cfg);
        assert_eq!(ocr.backend(), "none");
        assert!(ocr.wait_init().is_ok());
        let img = RgbaImage::new(8, 8);
        assert_eq!(ocr.recognize(&img).unwrap(), "");
    }

    #[test]
    fn unknown_or_none_backend_is_disabled() {
        for backend in ["none", "tesseract"] {
            let cfg = OcrConfig {
                enabled: true,
                backend: backend.into(),
                language: String::new(),
            };
            let ocr = OcrHandle::spawn(&cfg);
            assert_eq!(ocr.backend(), "none", "backend {backend}");
            assert!(!ocr.is_configured());
        }
    }

    /// Real Windows OCR smoke test; run with:
    /// `cargo test -p leanrecalld -- --ignored windows_ocr_recognizes_text`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_ocr_recognizes_rendered_text() {
        // A large, high-contrast test pattern usually gets picked up as some
        // characters on systems with an English OCR pack.
        let mut cfg = OcrConfig::default();
        cfg.language = String::new();
        let mut ocr = OcrHandle::spawn(&cfg);
        let init = ocr.wait_init();
        println!("ocr backend={} init={init:?}", ocr.backend());
        if init.is_err() {
            return;
        }
        let img = RgbaImage::from_fn(600, 160, |x, y| {
            let bar = (x / 30) % 2 == 0 && (y / 15) % 2 == 0;
            if bar {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([255, 255, 255, 255])
            }
        });
        let text = ocr.recognize(&img).unwrap();
        println!("ocr text: {text:?}");
    }
}
