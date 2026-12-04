
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::downloader::{DownloadOptions, meta_path, part_path, pause_sentinel};
use crate::engine::{EngineSummary, backoff, total_style};
use crate::inputs::HttpInput;

pub const DEFAULT_BLOCK_SIZE: u64 = 128 * 1024;
const MAX_CONTROL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MERGED_RANGE: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZsyncManifest {
    pub version: u32,
    pub url: String,
    pub file: String,
    pub total: u64,
    pub block_size: u64,
    pub blocks: Vec<String>,
    pub total_blake3: String,
}

pub fn control_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_owned();
    s.push(".xget-zsync");
    PathBuf::from(s)
}

pub fn write_control(target: &Path, url: &str, block_size: u64) -> Result<PathBuf> {
    use std::io::Read;
    if !(4096..=64 * 1024 * 1024).contains(&block_size) {
        bail!("block size must be 4 KiB..64 MiB");
    }
    let mut f =
        std::fs::File::open(target).with_context(|| format!("cannot open {}", target.display()))?;
    let mut blocks = Vec::new();
    let mut total_h = blake3::Hasher::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; block_size as usize];
    loop {
        let mut got = 0;
        while got < buf.len() {
            match f.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => return Err(e).context(format!("cannot read {}", target.display())),
            }
        }
        if got == 0 {
            break;
        }
        total_h.update(&buf[..got]);
        blocks.push(blake3::hash(&buf[..got]).to_hex().to_string());
        total += got as u64;
    }
    let m = ZsyncManifest {
        version: 1,
        url: url.to_string(),
        file: target
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into()),
        total,
        block_size,
        blocks,
        total_blake3: total_h.finalize().to_hex().to_string(),
    };
    let cp = control_path(target);
    let raw = serde_json::to_string_pretty(&m)?;
    std::fs::write(&cp, raw)?;
    Ok(cp)
}

pub fn control_matches(target: &Path, url: &str) -> bool {
    let raw = match std::fs::read_to_string(control_path(target)) {
        Ok(r) => r,
        Err(_) => return false,
    };
    serde_json::from_str::<ZsyncManifest>(&raw)
        .is_ok_and(|m| m.url == url && m.total > 0 && !m.blocks.is_empty())
}

pub async fn delta_download(
    url: &str,
    target: &Path,
    opts: &DownloadOptions,
) -> Result<EngineSummary> {
    let part = part_path(target);
    let meta = meta_path(target);
    let sentinel = pause_sentinel(target);
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let started = std::time::Instant::now();
    let manifest = match fetch_manifest(url).await? {
        Some(m) => {
            use crate::engine::Input;
            let remote_total = HttpInput::new(url.to_owned()).size().await.unwrap_or(None);
            if remote_total.is_some_and(|n| n != m.total) {
                eprintln!(
                    "xget delta: stale control (remote {n} vs control {}) - full download",
                    m.total,
                    n = remote_total.unwrap()
                );
                None
            } else {
                Some(m)
            }
        }
        None => None,
    };
    match manifest {
        Some(m) => {
            assemble_from_manifest(url, target, &m, opts, &part, &meta, &sentinel, started).await
        }
        None => {
            let input = HttpInput::new(url.to_owned());
            let op = crate::engine::Operation::Download(crate::engine::DownloadParams {
                connections: opts.connections,
                speed_limit_bps: opts.speed_limit_bps,
                retries: opts.retries,
                mirrors: opts.mirrors.clone(),
                allow_h3: opts.allow_h3,
                auto_mirror: opts.auto_mirror,
                proxy: opts.proxy.clone(),
});
            let out = crate::engine::Output::File(target.to_path_buf());
            let sum = crate::engine::run_input(&input, &op, &out).await?;
            let _ = write_control(target, url, DEFAULT_BLOCK_SIZE);
            let secs = started.elapsed().as_secs_f64().max(0.001);
            Ok(EngineSummary {
                total_bytes: sum.total_bytes,
                elapsed_secs: secs,
                avg_bps: sum.total_bytes as f64 / secs,
                mirrors: vec![],
            })
        }
    }
}

async fn fetch_manifest(url: &str) -> Result<Option<ZsyncManifest>> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .context("cannot create HTTP client")?;
    let resp = client
        .get(format!("{url}.xget-zsync"))
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .with_context(|| format!("cannot fetch {url}.xget-zsync"))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let raw = resp.bytes().await.context("cannot read control body")?;
    if raw.len() as u64 > MAX_CONTROL_BYTES {
        bail!("control file too large ({} bytes)", raw.len());
    }
    let m: ZsyncManifest = serde_json::from_slice(&raw).context("bad .xget-zsync JSON")?;
    if m.version != 1 || m.total == 0 || m.blocks.is_empty() {
        bail!("bad .xget-zsync contents for {url}");
    }
    if !(4096..=64 * 1024 * 1024).contains(&m.block_size) {
        bail!("bad block size in .xget-zsync for {url}");
    }
    let expect_blocks = m.total.div_ceil(m.block_size) as usize;
    if m.blocks.len() != expect_blocks {
        bail!("block count mismatch in .xget-zsync for {url}");
    }
    Ok(Some(m))
}

#[allow(clippy::too_many_arguments)]
async fn assemble_from_manifest(
    url: &str,
    target: &Path,
    m: &ZsyncManifest,
    opts: &DownloadOptions,
    part: &Path,
    meta: &Path,
    sentinel: &Path,
    started: std::time::Instant,
) -> Result<EngineSummary> {
    use std::io::Read;
    let usable = std::fs::metadata(target).map(|md| md.len()).unwrap_or(0) == m.total;
    let mut missing: Vec<u64> = Vec::new();
    if usable {
        let mut f = std::fs::File::open(target)
            .with_context(|| format!("cannot open {}", target.display()))?;
        let mut buf = vec![0u8; 1024 * 1024];
        for (i, expect) in m.blocks.iter().enumerate() {
            let block_len = m.block_size.min(m.total - i as u64 * m.block_size);
            let mut hasher = blake3::Hasher::new();
            let mut left = block_len;
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                let mut got = 0;
                while got < want {
                    match f.read(&mut buf[got..want]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(e) => {
                            return Err(e)
                                .with_context(|| format!("cannot read {}", target.display()));
                        }
                    }
                }
                if got == 0 {
                    break;
                }
                hasher.update(&buf[..got]);
                left -= got as u64;
                if got < want {
                    break;
                }
            }
            if left != 0
                || !hasher
                    .finalize()
                    .to_hex()
                    .to_string()
                    .eq_ignore_ascii_case(expect.trim())
            {
                missing.push(i as u64);
            }
        }
    } else {
        missing = (0..m.blocks.len() as u64).collect();
    }
    if missing.is_empty() {
        let secs = started.elapsed().as_secs_f64().max(0.001);
        let _ = write_control(target, url, m.block_size);
        return Ok(EngineSummary {
            total_bytes: m.total,
            elapsed_secs: secs,
            avg_bps: m.total as f64 / secs,
            mirrors: vec![],
        });
    }

    let pb = indicatif::ProgressBar::new(m.total);
    pb.set_style(total_style());
    pb.set_message("delta");
    let limiter = opts.speed_limit_bps.map(crate::engine::Limiter::new);
    let ranges = merge_ranges(&missing, m.block_size, m.total);
    let http = HttpInput::new(url.to_owned());
    {
        use std::io::{Seek, Write};
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(part)?;
        f.set_len(m.total)?;
        if usable {
            use std::io::Seek;
            let mut src = std::fs::File::open(target)
                .with_context(|| format!("cannot open {}", target.display()))?;
            f.seek(std::io::SeekFrom::Start(0))?;
            std::io::copy(&mut src, &mut f)
                .with_context(|| format!("cannot stage {}", part.display()))?;
        }
        let mut done = (m.blocks.len() as u64 - missing.len() as u64) * m.block_size;
        done = done.min(m.total);
        pb.set_position(done);
        let mut attempt = 0u32;
        'ranges: for (from, len) in ranges {
            loop {
                if sentinel.exists() {
                    pb.finish_and_clear();
                    bail!("__XGET_PAUSED__");
                }
                use crate::engine::Input;
                match http.read_range(from, len).await {
                    Ok(bytes) => {
                        if bytes.len() as u64 != len {
                            pb.finish_and_clear();
                            bail!("delta range short: got {} of {len} bytes", bytes.len());
                        }
                        f.seek(std::io::SeekFrom::Start(from))?;
                        f.write_all(&bytes)?;
                        done += len;
                        pb.set_position(done.min(m.total));
                        if let Some(l) = limiter.as_ref() {
                            l.consume(len).await;
                        }
                        let segs = serde_json::json!([{"start": 0, "end": m.total, "done": done.min(m.total)}]);
                        crate::engine::save_json(
                            meta,
                            &serde_json::json!({"url": url, "total": m.total, "segments": segs}),
                        );
                        attempt = 0;
                        continue 'ranges;
                    }
                    Err(e) => {
                        if attempt >= opts.retries {
                            pb.finish_and_clear();
                            return Err(e).context("delta range fetch failed");
                        }
                        backoff(attempt).await;
                        attempt += 1;
                    }
                }
            }
        }
        f.flush()?;
    }
    pb.finish_with_message("delta done");
    {
        use std::io::Read;
        let mut vf = std::fs::File::open(part).context("cannot read assembled delta")?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = vf.read(&mut buf).context("cannot read assembled delta")?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        if hasher.finalize().to_hex().to_string() != m.total_blake3.to_lowercase() {
            let _ = std::fs::remove_file(part);
            bail!("delta verification failed for {url} (total blake3 mismatch)");
        }
    }
    std::fs::rename(part, target)
        .with_context(|| format!("cannot rename {} to {}", part.display(), target.display()))?;
    let _ = std::fs::remove_file(meta);
    let _ = std::fs::remove_file(sentinel);
    let _ = write_control(target, url, m.block_size);
    let secs = started.elapsed().as_secs_f64().max(0.001);
    Ok(EngineSummary {
        total_bytes: m.total,
        elapsed_secs: secs,
        avg_bps: m.total as f64 / secs,
        mirrors: vec![],
    })
}

fn merge_ranges(missing: &[u64], block_size: u64, total: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    let mut cur: Option<(u64, u64)> = None;
    for &b in missing {
        match cur {
            Some((first, n)) if b == first + n => {
                let grown = (n + 1) * block_size;
                if grown > MAX_MERGED_RANGE {
                    out.push((first * block_size, n * block_size));
                    cur = Some((b, 1));
                } else {
                    cur = Some((first, n + 1));
                }
            }
            Some((first, n)) => {
                out.push((first * block_size, n * block_size));
                cur = Some((b, 1));
            }
            None => cur = Some((b, 1)),
        }
    }
    if let Some((first, n)) = cur {
        let from = first * block_size;
        let len = (n * block_size).min(total.saturating_sub(from));
        if len > 0 {
            out.push((from, len));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(seed: u8, n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| (i.wrapping_add(seed as usize) * 13 % 251) as u8)
            .collect()
    }

    fn tmpdir(tag: &str) -> (TempGuard, PathBuf) {
        let d = std::env::temp_dir().join(format!("xget-delta-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        (TempGuard(d.clone()), d)
    }

    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn control_matches_url_and_rejects_stale() {
        let (_g, dir) = tmpdir("match");
        let f = dir.join("v.bin");
        std::fs::write(&f, sample(1, 10_000)).unwrap();
        write_control(&f, "http://h/v.bin", 4096).unwrap();
        assert!(control_matches(&f, "http://h/v.bin"));
        assert!(!control_matches(&f, "http://h/other.bin"));
        assert!(!control_matches(&dir.join("missing.bin"), "http://h/v.bin"));
    }

    #[test]
    fn control_roundtrip_and_range_merging() {
        let (_g, dir) = tmpdir("ctl");
        let f = dir.join("v.bin");
        std::fs::write(&f, sample(1, 300_000)).unwrap();
        let cp = write_control(&f, "http://h/v.bin", 64 * 1024).unwrap();
        assert_eq!(cp, control_path(&f));
        let m: ZsyncManifest =
            serde_json::from_str(&std::fs::read_to_string(&cp).unwrap()).unwrap();
        assert_eq!(m.blocks.len(), 300_000u64.div_ceil(64 * 1024) as usize);
        assert_eq!(m.total, 300_000);
        let ranges = merge_ranges(&[0, 1, 2, 5], 10, 100);
        assert_eq!(ranges, vec![(0, 30), (50, 10)]);
        assert!(merge_ranges(&[], 10, 100).is_empty());
    }

    struct MockOrigin {
        base: String,
        ranged_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl MockOrigin {
        async fn start(file: Vec<u8>, control: Vec<u8>) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let ranged = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let ranged_clone = ranged.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else {
                        break;
                    };
                    let file = file.clone();
                    let control = control.clone();
                    let ranged = ranged_clone.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 65536];
                        while let Ok(n) = AsyncReadExt::read(&mut s, &mut buf).await {
                            if n == 0 {
                                break;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]).to_string();
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .to_string();
                            let is_control = path.ends_with(".xget-zsync");
                            let body: &[u8] = if is_control { &control } else { &file };
                            let ctype = if is_control {
                                "application/json"
                            } else {
                                "application/octet-stream"
                            };
                            let range = req.lines().find_map(|l| {
                                l.strip_prefix("Range:")
                                    .or_else(|| l.strip_prefix("range:"))
                                    .map(|v| v.trim().to_string())
                            });
                            if let Some(r) = range {
                                let nums: Vec<u64> = r
                                    .trim_start_matches("bytes=")
                                    .split('-')
                                    .map(|x| x.parse().unwrap_or(0))
                                    .collect();
                                let (from, to) = (nums[0], nums[1].min(body.len() as u64 - 1));
                                let slice = body[from as usize..=to as usize].to_vec();
                                ranged.fetch_add(
                                    slice.len() as u64,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                let h = format!(
                                    "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {from}-{to}/{}\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: keep-alive\r\n\r\n",
                                    body.len(),
                                    slice.len()
                                );
                                let _ = AsyncWriteExt::write_all(&mut s, h.as_bytes()).await;
                                let _ = AsyncWriteExt::write_all(&mut s, &slice).await;
                                continue;
                            }
                            let h = format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: keep-alive\r\n\r\n",
                                body.len()
                            );
                            let _ = AsyncWriteExt::write_all(&mut s, h.as_bytes()).await;
                            let _ = AsyncWriteExt::write_all(&mut s, body).await;
                        }
                    });
                }
            });
            Self {
                base,
                ranged_bytes: ranged,
            }
        }
    }

    fn write_control_bytes(url: &str, data: &[u8], bs: u64) -> Vec<u8> {
        let blocks = data
            .chunks(bs as usize)
            .map(|c| blake3::hash(c).to_hex().to_string())
            .collect::<Vec<_>>();
        let m = ZsyncManifest {
            version: 1,
            url: url.to_string(),
            file: "v.bin".into(),
            total: data.len() as u64,
            block_size: bs,
            blocks,
            total_blake3: blake3::hash(data).to_hex().to_string(),
        };
        serde_json::to_vec(&m).unwrap()
    }

    fn opts() -> DownloadOptions {
        DownloadOptions {
            connections: 2,
            retries: 2,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn pulls_only_changed_blocks() {
        let bs = 64 * 1024;
        let v1 = sample(1, 500_000);
        let mut v2 = v1.clone();
        v2[70_000..72_000].copy_from_slice(&sample(9, 2000));
        v2[400_000..402_000].copy_from_slice(&sample(9, 2000));

        let (_g, dir) = tmpdir("delta");
        let target = dir.join("v.bin");
        std::fs::write(&target, &v1).unwrap();
        let origin = MockOrigin::start(
            v2.clone(),
            write_control_bytes("http://placeholder/v.bin", &v2, bs),
        )
        .await;
        let file_url = format!("{}/v.bin", origin.base);

        delta_download(&file_url, &target, &opts()).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), v2);
        let pulled = origin
            .ranged_bytes
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            pulled <= 3 * bs,
            "pulled {pulled} > 3 blocks (changed: 2)"
        );
        assert!(pulled >= 2 * 1024, "something must have been pulled");
    }

    #[tokio::test]
    async fn falls_back_to_full_without_control() {
        let v = sample(3, 200_000);
        let origin_file = v.clone();
        let origin_file2 = origin_file.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let v = origin_file2.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 65536];
                    while let Ok(n) = AsyncReadExt::read(&mut s, &mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if path.ends_with(".xget-zsync") {
                            let _ = AsyncWriteExt::write_all(&mut s, b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: keep-alive\r\n\r\n").await;
                            continue;
                        }
                        let range = req.lines().find_map(|l| {
                            l.strip_prefix("Range:")
                                .or_else(|| l.strip_prefix("range:"))
                                .map(|v| v.trim().to_string())
                        });
                        if let Some(r) = range {
                            let nums: Vec<u64> = r
                                .trim_start_matches("bytes=")
                                .split('-')
                                .map(|x| x.parse().unwrap_or(0))
                                .collect();
                            let (from, to) = (nums[0], nums[1].min(v.len() as u64 - 1));
                            let slice = v[from as usize..=to as usize].to_vec();
                            let h = format!(
                                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {from}-{to}/{}\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: keep-alive\r\n\r\n",
                                v.len(),
                                slice.len()
                            );
                            let _ = AsyncWriteExt::write_all(&mut s, h.as_bytes()).await;
                            let _ = AsyncWriteExt::write_all(&mut s, &slice).await;
                        } else {
                            let h = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: keep-alive\r\n\r\n",
                                v.len()
                            );
                            let _ = AsyncWriteExt::write_all(&mut s, h.as_bytes()).await;
                            let _ = AsyncWriteExt::write_all(&mut s, &v).await;
                        }
                    }
                });
            }
        });
        let (_g, dir) = tmpdir("fallback");
        let target = dir.join("v.bin");
        let url = format!("{base}/v.bin");
        delta_download(&url, &target, &opts()).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), v);
        assert!(
            control_path(&target).exists(),
            "fallback zostawia lokalny .xget-zsync"
        );
    }
}
