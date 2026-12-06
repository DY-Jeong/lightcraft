use super::load::{load_vec, load_vec_pair, load_vec_reduced};
use super::preview::{fit_box, fs_preview_loader, fs_review_probe, preview_orientation};
use super::probe::probe_bytes;
use super::{Arc, DenoiseSpec, FileLoader, FileProbe, Filter, PairLoader, ProbeInfo, ReducedLoader, fit};
use crate::media::RawDecode;

/// The file's first [`lightcraft_raw::PREVIEW_PREFIX`] bytes (or the whole file when it is shorter),
/// which is what every format [`lightcraft_raw::bounded_preview`] covers keeps its pointer in.
pub(super) fn read_prefix(file: &mut std::fs::File, path: &str, total: u64) -> Result<Vec<u8>, String> {
    let len = lightcraft_raw::PREVIEW_PREFIX.min(usize::try_from(total).unwrap_or(usize::MAX));
    read_prefix_at(file, path, len as u64)
}

/// The file's first `len` bytes, read from the start.
pub(super) fn read_prefix_at(file: &mut std::fs::File, path: &str, len: u64) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let len = usize::try_from(len).map_err(|_| format!("{path}: file too large"))?;
    let mut prefix = vec![0u8; len];
    file.seek(SeekFrom::Start(0)).map_err(|e| format!("{path}: {e}"))?;
    file.read_exact(&mut prefix).map_err(|e| format!("{path}: {e}"))?;
    Ok(prefix)
}

/// The end of a Fuji RAF's preview block, from the two big-endian u32s every RAF header carries at
/// 84 (offset) and 88 (length) — the same fields `lightcraft_raw`'s RAF reader uses, read here
/// without the rest of the file so the prefix can be made big enough first.
pub(super) fn raf_preview_extent(prefix: &[u8]) -> Option<u64> {
    if !prefix.starts_with(b"FUJIFILMCCD-RAW") {
        return None;
    }
    let u32_at = |at: usize| prefix.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]])).map(u64::from);
    let (offset, len) = (u32_at(84)?, u32_at(88)?);
    (offset > 0 && len > 0).then(|| offset.checked_add(len)).flatten()
}

/// The display-ready preview of a raw whose embedded JPEG was already located: the counterpart of
/// [`embedded_preview_srgb`] for [`preview_window`], which does not re-read the container.
/// `adobe_rgb`: the container declares the preview Adobe RGB ([`PreviewRead::adobe_rgb`]), applied
/// as [`decode_raw_preview`] applies it. `None` when the bytes are not a decodable image.
pub(super) fn quick_image_srgb(header: &[u8], window: &[u8], adobe_rgb: bool, max_edge: usize) -> Option<lightcraft_raster::Rgba8> {
    // a plain sRGB camera JPEG (nearly all of them) straight to 8-bit (PERF-CULL-3: 45 MP preview
    // of an EOS R5 C fitted to 2560 px, 194 → ~110 ms); anything else takes the general decode
    let edge = u32::try_from(max_edge).unwrap_or(u32::MAX);
    if !adobe_rgb && let Ok(Some((image, orientation))) = lightcraft_codecs::decode_jpeg_srgb8_fit(window, edge, edge) {
        return Some(image.oriented(preview_orientation(header, orientation)));
    }
    let decoded = if adobe_rgb && window.starts_with(&[0xff, 0xd8]) {
        lightcraft_codecs::decode_jpeg_with_fallback(window, fit_box(max_edge), lightcraft_codecs::NamedSpace::AdobeRgb)
    } else {
        lightcraft_codecs::decode(window, fit_box(max_edge))
    };
    let mut d = decoded.ok()?;
    if d.image.width.max(d.image.height) > max_edge {
        d.image = fit(&d.image, max_edge, max_edge, Filter::Box);
        d.alpha = None;
    }
    // The JPEG's own EXIF orientation, else the raw's (from its header), as the whole-file path does
    Some(d.to_srgb8().oriented(preview_orientation(header, d.orientation)))
}

/// The filesystem-backed [`PairLoader`]: the file is read and decoded once, and developed as usual and from the photo's
/// denoised picture. It holds two pictures at once, so it counts for more at the memory gate than a plain load.
pub fn fs_pair_loader() -> PairLoader {
    Arc::new(|path: &str, max_edge: usize, spec: &DenoiseSpec, with: RawDecode<'_>| {
        let len = std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0);
        let weight = len * if max_edge <= crate::media::SourceLevel::Thumb.max_edge() { 4 } else { 10 };
        let gate = crate::memory::work_gate();
        let _permit =
            (!crate::memory::is_import()).then(|| if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) });
        let bytes = crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
        let r = load_vec_pair(bytes, max_edge, spec, with);
        crate::memory::release();
        r
    })
}

/// Filesystem-backed hooks (native). On the web the host installs bytes-based hooks instead.
///
/// Decode memory is bounded by [`crate::memory::work_gate`]: background loads (grid
/// thumbnails, neighbour prefetch: [`crate::memory::in_background`]) wait while
/// too much is in flight, each counting its file's size times the expansion of decoding it;
/// interactive loads (the loupe, exports) never wait — they are counted, so background work
/// yields to them. Import probes and review thumbnails use independent
/// [`crate::memory::import_gate`] reservations; nested hooks do not acquire a second permit.
pub fn fs_hooks() -> (FileLoader, FileProbe) {
    let loader: FileLoader =
        Arc::new(|path: &str, max_edge: usize, with: RawDecode<'_>| fs_load(path, max_edge, |bytes| load_vec(bytes, max_edge, with)));
    let probe: FileProbe = Arc::new(|path: &str| {
        // one open, then everything from the open file: its size and modification time are not
        // round trips of their own (on a network share each of them is one)
        let file = crate::read_file::open_for_read(path).map_err(|e| format!("{path}: {e}"))?;
        let meta = file.metadata().ok();
        let len = meta.as_ref().map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
        let _permit = (!crate::memory::is_import()).then(|| crate::memory::import_gate().acquire(len));
        let bytes = crate::read_file::read_open(file, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
        let mut info = probe_bytes(path, &bytes)?;
        info.file_modified = meta.as_ref().and_then(modified_iso);
        info.source_modified = meta.as_ref().and_then(|m| m.modified().ok());
        Ok(info)
    });
    (loader, probe)
}

/// The filesystem [`ReducedLoader`]: [`load_vec_reduced`] of the file, gated like [`fs_hooks`]' loader.
pub fn fs_reduced_loader() -> ReducedLoader {
    Arc::new(|path: &str, max_edge: usize, with: RawDecode<'_>| fs_load(path, max_edge, |bytes| load_vec_reduced(bytes, max_edge, with)))
}

/// Read `path` and `load` it, waiting on [`crate::memory::work_gate`] as [`fs_hooks`] explains.
fn fs_load<T>(path: &str, max_edge: usize, load: impl FnOnce(Vec<u8>) -> Result<T, String>) -> Result<T, String> {
    let len = std::fs::metadata(path).map(|m| usize::try_from(m.len()).unwrap_or(usize::MAX)).unwrap_or(0);
    let weight = len.saturating_mul(if max_edge <= crate::media::SourceLevel::Thumb.max_edge() { 3 } else { 6 });
    let gate = crate::memory::work_gate();
    let _permit =
        (!crate::memory::is_import()).then(|| if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) });
    let bytes = crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
    let r = load(bytes);
    // the file, the samples and the intermediate images are gone: give their pages back
    crate::memory::release();
    r
}

/// A private verified copy awaiting final naming. Failed/duplicate/cancelled work removes it.
#[derive(Debug)]
pub struct StagedImport {
    pub(crate) path: std::path::PathBuf,
}
impl Drop for StagedImport {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub type FileStager =
    Arc<dyn Fn(&str, &std::path::Path, Option<ProbeInfo>, &std::sync::atomic::AtomicBool) -> Result<(ProbeInfo, StagedImport), String> + Send + Sync>;
pub type FileHasher = Arc<dyn Fn(&str, &std::sync::atomic::AtomicBool) -> Result<String, String> + Send + Sync>;

pub(crate) fn hash_import_file(path: &str, cancel: &std::sync::atomic::AtomicBool) -> Result<String, String> {
    use std::io::Read;
    let mut file = crate::read_file::open_for_read(path).map_err(|e| format!("{path}: {e}"))?;
    let before = file.metadata().map_err(|e| e.to_string())?;
    let mut hash = lightcraft_preview::Hasher128::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut read = 0u64;
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let Some(chunk) = buf.get(..n) else { return Err("invalid read length".into()) };
        hash.update(chunk);
        read = read.saturating_add(n as u64);
    }
    let after = file.metadata().map_err(|e| e.to_string())?;
    if read != before.len() || before.len() != after.len() || before.modified().ok() != after.modified().ok() {
        return Err(format!("{path}: source changed while reading"));
    }
    Ok(hash.finish().to_string())
}

/// Bounded parallel transfers: source reads share import reservations, not face decode slots.
pub(crate) fn stage_files(
    stager: &FileStager,
    root: &std::path::Path,
    files: &[(String, Option<ProbeInfo>)],
    cancel: &std::sync::atomic::AtomicBool,
) -> Vec<Result<(ProbeInfo, StagedImport), String>> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let run = |i: usize| {
        let Some((path, cached)) = files.get(i) else { return Err("missing source".into()) };
        let weight = if cached.as_ref().is_some_and(|i| i.header_complete) {
            2 << 20
        } else {
            std::fs::metadata(path).map(|m| usize::try_from(m.len()).unwrap_or(usize::MAX).saturating_add(1 << 20)).unwrap_or(1 << 20)
        };
        let Some(_held) = crate::memory::import_gate().acquire_cancel(weight, cancel) else { return Err("cancelled".into()) };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| stager(path, root, cached.clone(), cancel)))
            .unwrap_or_else(|_| Err("copy worker failed".into()))
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        let next = AtomicUsize::new(0);
        let results = std::sync::Mutex::new((0..files.len()).map(|_| None).collect::<Vec<_>>());
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..crate::import::workers(files.len()).min(2) {
                let (run, next, results) = (&run, &next, &results);
                #[cfg(test)]
                let fault = crate::import_move::injected_fault();
                if let Ok(handle) = std::thread::Builder::new().name("lightcraft-import-copy".into()).spawn_scoped(scope, move || {
                    #[cfg(test)]
                    crate::import_move::inject(fault);
                    loop {
                        let i = next.fetch_add(1, Relaxed);
                        if i >= files.len() {
                            break;
                        }
                        let result = run(i);
                        if let Some(slot) = results.lock().unwrap_or_else(|e| e.into_inner()).get_mut(i) {
                            *slot = Some(result);
                        }
                    }
                }) {
                    handles.push(handle);
                }
            }
            for handle in handles {
                if handle.join().is_err() {
                    log::warn!("import copy worker stopped unexpectedly");
                }
            }
        });
        results.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().enumerate().map(|(i, result)| result.unwrap_or_else(|| run(i))).collect()
    }
    #[cfg(target_arch = "wasm32")]
    {
        (0..files.len()).map(run).collect()
    }
}

/// Read the source once: copy and hash in the same loop, then probe/hash the destination
/// to verify its bytes. The source is never reread to verify the copy.
fn fs_stager() -> FileStager {
    Arc::new(|path, root, cached, cancel| {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering::Relaxed;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
        let mut src = crate::read_file::open_for_read(path).map_err(|e| format!("{path}: {e}"))?;
        let before = src.metadata().map_err(|e| e.to_string())?;
        let (stage, mut dst) = loop {
            if cancel.load(Relaxed) {
                return Err("cancelled".into());
            }
            let name = format!(".lightcraft-import-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Relaxed));
            let file = root.join(name);
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&file) {
                Ok(dst) => break (StagedImport { path: file }, dst),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        };
        let mut hash = lightcraft_preview::Hasher128::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut copied = 0u64;
        loop {
            if cancel.load(Relaxed) {
                return Err("cancelled".into());
            }
            let n = src.read(&mut buf).map_err(|e| format!("{path}: {e}"))?;
            if n == 0 {
                break;
            }
            let Some(chunk) = buf.get(..n) else { return Err("invalid read length".into()) };
            hash.update(chunk);
            dst.write_all(chunk).map_err(|e| e.to_string())?;
            copied = copied.saturating_add(n as u64);
        }
        let after = src.metadata().map_err(|e| e.to_string())?;
        if copied != before.len() || before.len() != after.len() || before.modified().ok() != after.modified().ok() {
            return Err(format!("{path}: source changed while copying"));
        }
        dst.sync_all().map_err(|e| e.to_string())?;
        if let Ok(t) = before.modified() {
            let _ = dst.set_modified(t);
        }
        drop(dst);
        let expected = hash.finish().to_string();
        let mut info =
            match cached.filter(|info| info.header_complete && info.file_size == before.len() && info.source_modified == before.modified().ok()) {
                Some(mut info) => {
                    let verified = hash_import_file(&stage.path.to_string_lossy(), cancel)?;
                    if verified != expected {
                        return Err(format!("{path}: the copy differs from the original"));
                    }
                    info.content_hash = Some(verified);
                    info.deferred_hash = false;
                    info
                }
                None => {
                    let bytes = crate::read_file::read_regular(&stage.path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| e.to_string())?;
                    let info = probe_bytes(path, &bytes)?;
                    if info.content_hash.as_deref() != Some(expected.as_str()) {
                        return Err(format!("{path}: the copy differs from the original"));
                    }
                    info
                }
            };
        info.file_modified = file_modified(path);
        info.source_modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        Ok((info, stage))
    })
}

/// `path`'s modification time as ISO 8601 (see [`ProbeInfo::file_modified`]); `None` when the
/// filesystem doesn't say or the time is before 1970.
pub(super) fn file_modified(path: &str) -> Option<String> {
    modified_iso(&std::fs::metadata(path).ok()?)
}

impl crate::Session {
    /// Install the filesystem file hooks (desktop, CLI, MCP headless), and on macOS the Apple Photos
    /// runner ([`crate::apple_photos::osascript`]; installed, not run).
    pub fn with_fs(mut self) -> Self {
        let (l, p) = fs_hooks();
        self.media.file_loader = Some(l);
        self.media.reduced_loader = Some(fs_reduced_loader());
        self.media.file_probe = Some(p);
        self.media.file_stager = Some(fs_stager());
        self.media.file_hasher = Some(Arc::new(hash_import_file));
        self.media.file_header_probe = Some(fs_review_probe());
        self.media.preview_loader = Some(fs_preview_loader());
        self.media.denoise.loader = Some(fs_pair_loader());
        #[cfg(target_os = "macos")]
        {
            self.apple_photos = Some(crate::apple_photos::osascript());
        }
        self
    }
}

/// The modification time in `meta` as ISO 8601 (see [`ProbeInfo::file_modified`]); `None` when the
/// filesystem doesn't say or the time is before 1970.
fn modified_iso(meta: &std::fs::Metadata) -> Option<String> {
    let t = meta.modified().ok()?;
    let secs = i64::try_from(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()).ok()?;
    Some(crate::import::local_civil(secs))
}
