// Resumable background file downloads for the on-device models (Whisper, Qwen,
// Kokoro). Streams to a `<dst>.part` temp and renames into place only once the
// whole file has arrived, so a file at `dst` is always complete. If a `.part`
// from an interrupted download is present, it resumes from there via an HTTP
// range request; a server that ignores ranges falls back to a fresh download.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use reqwest::header::RANGE;
use reqwest::StatusCode;

// CommonCrypto (libSystem, always linked), so hashing needs no extra crate.
// `CC_SHA256_CTX` is 104 bytes: two u32 counts, eight u32 of state, sixteen u32
// of buffer. All fields are u32, so this layout and alignment match the C struct.
type Sha256Ctx = [u32; 26];
extern "C" {
    fn CC_SHA256_Init(ctx: *mut Sha256Ctx) -> i32;
    fn CC_SHA256_Update(ctx: *mut Sha256Ctx, data: *const u8, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, ctx: *mut Sha256Ctx) -> i32;
}

/// Lowercase hex SHA-256 of a file, streamed so a 3 GB model stays off the heap.
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut ctx: Sha256Ctx = [0; 26];
    let mut digest = [0u8; 32];
    let mut buf = vec![0u8; 1 << 20];
    // SAFETY: `ctx` has the size and alignment of CC_SHA256_CTX and outlives the calls.
    unsafe { CC_SHA256_Init(&mut ctx) };
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        // SAFETY: `ctx` is initialized and `buf` holds `n` (at most 1 MiB) valid bytes.
        unsafe { CC_SHA256_Update(&mut ctx, buf.as_ptr(), n as u32) };
    }
    // SAFETY: `digest` is the 32 bytes the function writes; `ctx` is initialized.
    unsafe { CC_SHA256_Final(digest.as_mut_ptr(), &mut ctx) };
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Move a finished `.part` into place, but only if it matches `sha256`. Model
/// files are parsed by native C++ code, so a tampered or corrupt one must never
/// be loaded. A mismatch deletes the partial so a retry starts clean.
fn publish(part: &Path, dst: &Path, sha256: Option<&str>) -> Result<()> {
    match sha256 {
        Some(want) => {
            let got = sha256_file(part)?;
            if got != want {
                let _ = std::fs::remove_file(part);
                return Err(anyhow!(
                    "checksum mismatch for {}: expected {want}, got {got}",
                    dst.display()
                ));
            }
        }
        None => log::warn!(
            "download: no known checksum for {}; using it unverified",
            dst.display()
        ),
    }
    std::fs::rename(part, dst)?;
    Ok(())
}

/// Download `url` to `dst`, resuming a partial `<dst>.part` when the server
/// supports it. `on_progress(downloaded, total)` reports cumulative bytes; `total`
/// is 0 when the server sends no length. The file must match `sha256` when given.
pub async fn to_file(
    url: &str,
    dst: &Path,
    sha256: Option<&'static str>,
    on_progress: impl Fn(u64, u64),
) -> Result<()> {
    let part = dst.with_extension("part");
    let client = reqwest::Client::new();
    // Bytes already fetched by a prior (interrupted) attempt.
    let mut resume_from = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);

    loop {
        let mut req = client.get(url);
        if resume_from > 0 {
            req = req.header(RANGE, format!("bytes={resume_from}-"));
        }
        let mut resp = req.send().await?;
        let status = resp.status();

        // Our saved offset is past the end (stale/oversized partial): discard and
        // restart from scratch.
        if status == StatusCode::RANGE_NOT_SATISFIABLE && resume_from > 0 {
            let _ = std::fs::remove_file(&part);
            resume_from = 0;
            continue;
        }
        if !status.is_success() {
            return Err(anyhow!("download {url} failed: HTTP {status}"));
        }

        // 206 => the range was honored, append to the partial. Anything else
        // (typically 200) means the server ignored it, so start the file over.
        let resuming = resume_from > 0 && status == StatusCode::PARTIAL_CONTENT;
        // On a 206 the Content-Length is the REMAINING bytes, so add what we have.
        let body_len = resp.content_length().unwrap_or(0);
        let total = if resuming {
            resume_from + body_len
        } else {
            body_len
        };

        if let Some(dir) = part.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let mut file = if resuming {
            std::fs::OpenOptions::new().append(true).open(&part)?
        } else {
            std::fs::File::create(&part)? // truncates any non-resumable partial
        };

        let mut written = if resuming { resume_from } else { 0 };
        let mut last_emit = written;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk)?;
            written += chunk.len() as u64;
            // Throttle to ~1 MB steps so we don't flood the event bus.
            if written - last_emit >= 1_000_000 {
                on_progress(written, total);
                last_emit = written;
            }
        }
        file.flush().ok();
        drop(file);

        // Only publish a complete file — guards a silently truncated stream from
        // being renamed into place as if it were whole.
        if total > 0 && written != total {
            return Err(anyhow!(
                "download {url} incomplete: {written}/{total} bytes"
            ));
        }
        let target = dst.to_path_buf();
        tokio::task::spawn_blocking(move || publish(&part, &target, sha256)).await??;
        on_progress(written, total.max(written));
        return Ok(());
    }
}

/// Delete orphaned `*.part` temp files in `dirs` — leftovers from interrupted
/// downloads of models the user no longer has selected — while keeping any whose
/// path is in `keep` (the currently configured models, whose downloads may still
/// resume from their partial).
pub fn sweep_stale_parts(dirs: &[PathBuf], keep: &HashSet<PathBuf>) {
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "part")
                && !keep.contains(&p)
                && std::fs::remove_file(&p).is_ok()
            {
                log::info!("download: removed stale temp {}", p.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SHA-256 of "abc" (FIPS 180-2 test vector).
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn only_a_matching_checksum_is_published() {
        let dir = std::env::temp_dir().join(format!("murmur-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (part, dst) = (dir.join("m.part"), dir.join("m.bin"));

        std::fs::write(&part, b"abd").unwrap();
        assert!(publish(&part, &dst, Some(ABC)).is_err());
        assert!(!dst.exists() && !part.exists());

        std::fs::write(&part, b"abc").unwrap();
        publish(&part, &dst, Some(ABC)).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"abc");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
