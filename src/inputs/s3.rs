use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::downloader::{meta_path, part_path, pause_sentinel};
use crate::engine::{EngineSummary, Input, Operation, Output, backoff, total_style};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHUNK: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct S3Parts {
    pub bucket: String,
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub region: String,
    pub access: String,
    pub secret: String,
    pub session_token: Option<String>,
}

impl S3Config {
    pub fn from_env() -> Result<Self> {
        let access = std::env::var("AWS_ACCESS_KEY_ID").map_err(|_| {
            anyhow::anyhow!("set AWS_ACCESS_KEY_ID (and AWS_SECRET_ACCESS_KEY) to use s3://")
        })?;
        let secret = std::env::var("AWS_SECRET_ACCESS_KEY")
            .map_err(|_| anyhow::anyhow!("set AWS_SECRET_ACCESS_KEY to use s3://"))?;
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".into());
        let endpoint = std::env::var("AWS_ENDPOINT_URL")
            .unwrap_or_else(|_| format!("https://s3.{region}.amazonaws.com"));
        Ok(Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            region,
            access,
            secret,
            session_token: std::env::var("AWS_SESSION_TOKEN").ok(),
        })
    }

    #[cfg(test)]
    fn test(endpoint: &str) -> Self {
        Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            region: "us-east-1".into(),
            access: "TESTKEY".into(),
            secret: "TESTSECRET".into(),
            session_token: None,
        }
    }

    fn object_url(&self, parts: &S3Parts) -> String {
        format!(
            "{}/{}/{}",
            self.endpoint,
            parts.bucket,
            encode_path(&parts.key)
        )
    }
}

pub struct S3Input {
    pub url: String,
    cfg: S3Config,
}

impl S3Input {
    pub fn new(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        Self::parse(&url)?;
        Ok(Self {
            url,
            cfg: S3Config::from_env()?,
        })
    }

    #[cfg(test)]
    fn with_config(url: String, cfg: S3Config) -> Self {
        Self { url, cfg }
    }

    pub fn parse(url: &str) -> Result<S3Parts> {
        let u = url::Url::parse(url).with_context(|| format!("invalid S3 URL: {url}"))?;
        if u.scheme() != "s3" {
            bail!("not an s3 URL: {url}");
        }
        let bucket = u.host_str().unwrap_or("").to_string();
        if bucket.is_empty() {
            bail!("S3 URL has no bucket: {url}");
        }
        let key = u.path().trim_start_matches('/').to_string();
        if key.is_empty() {
            bail!("S3 URL points at a bucket, not an object: {url} (need s3://bucket/key)");
        }
        Ok(S3Parts {
            bucket,
            key: percent_decode(&key),
        })
    }

    fn client() -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(60))
            .build()
            .context("cannot create HTTP client")
    }

    async fn signed(&self, method: &str, range: Option<(u64, u64)>) -> Result<reqwest::Response> {
        let parts = Self::parse(&self.url)?;
        let url = self.cfg.object_url(&parts);
        let mut headers = BTreeMap::new();
        if let Some((from, len)) = range {
            headers.insert(
                "range".to_string(),
                format!("bytes={}-{}", from, from + len - 1),
            );
        }
        let (auth, date) = sign_request(
            method,
            &url,
            &headers,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            &self.cfg,
        )?;
        let client = Self::client()?;
        let mut req = client.request(method.parse()?, url.as_str());
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req = req
            .header("x-amz-date", date.as_str())
            .header(
                "x-amz-content-sha256",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            )
            .header("authorization", auth.as_str());
        if let Some(t) = self.cfg.session_token.as_deref() {
            req = req.header("x-amz-security-token", t);
        }
        req.send().await.context("s3 request failed")
    }
}

impl Input for S3Input {
    fn label(&self) -> &'static str {
        "s3"
    }

    async fn open(&self) -> Result<()> {
        match self.size().await? {
            Some(_) => Ok(()),
            None => bail!("s3 object not found: {}", self.url),
        }
    }

    async fn size(&self) -> Result<Option<u64>> {
        let resp = self.signed("HEAD", None).await?;
        if resp.status().is_success() {
            if let Some(v) = resp.headers().get(reqwest::header::CONTENT_LENGTH)
                && let Ok(s) = v.to_str()
                && let Ok(n) = s.trim().parse::<u64>()
            {
                return Ok(Some(n));
            }
            return Ok(None);
        }
        let resp = self.signed("GET", Some((0, 1))).await?;
        if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            if let Some(v) = resp.headers().get(reqwest::header::CONTENT_RANGE)
                && let Ok(s) = v.to_str()
                && let Some(total) = s
                    .rsplit('/')
                    .next()
                    .and_then(|t| t.trim().parse::<u64>().ok())
            {
                return Ok(Some(total));
            }
            return Ok(None);
        }
        if resp.status().is_success() {
            if let Some(v) = resp.headers().get(reqwest::header::CONTENT_LENGTH)
                && let Ok(s) = v.to_str()
                && let Ok(n) = s.trim().parse::<u64>()
            {
                return Ok(Some(n));
            }
            return Ok(None);
        }
        if resp.status() == reqwest::StatusCode::NOT_FOUND
            || resp.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Ok(None);
        }
        bail!("s3 size probe failed (HTTP {})", resp.status());
    }

    async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let resp = self.signed("GET", Some((offset, len))).await?;
        if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            return resp
                .bytes()
                .await
                .map(|b| b.to_vec())
                .context("cannot read s3 body");
        }
        if resp.status().is_success() {
            let body = resp.bytes().await.context("cannot read s3 body")?;
            let from = offset as usize;
            if from >= body.len() {
                return Ok(Vec::new());
            }
            let to = (from + len as usize).min(body.len());
            return Ok(body[from..to].to_vec());
        }
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("s3 object not found: {}", self.url);
        }
        bail!("s3 range read failed (HTTP {})", resp.status());
    }

    async fn download(&self, op: &Operation, out: &Output) -> Result<EngineSummary> {
        let (retries, limit) = match op {
            Operation::Download(p) => (p.retries, p.speed_limit_bps),
            _ => bail!("s3 input needs Operation::Download"),
        };
        let target = match out {
            Output::File(p) => p.clone(),
            _ => bail!("s3 input writes to Output::File only (use -o <PATH>)"),
        };
        let part = part_path(&target);
        let meta = meta_path(&target);
        let sentinel = pause_sentinel(&target);
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let total = self
            .size()
            .await?
            .with_context(|| format!("s3 object not found: {}", self.url))?;
        let mut done = std::fs::metadata(&part)
            .map(|m| m.len())
            .unwrap_or(0)
            .min(total);
        if done == total && done > 0 && target.exists() {
            let secs = 0.001;
            return Ok(EngineSummary {
                total_bytes: total,
                elapsed_secs: secs,
                avg_bps: total as f64 / secs,
                mirrors: vec![],
            });
        }

        let started = std::time::Instant::now();
        let pb = indicatif::ProgressBar::new(total);
        pb.set_style(total_style());
        pb.set_message(format!("s3 {}", short_file(&target)));
        pb.set_position(done);
        let limiter = limit.map(crate::engine::Limiter::new);
        let mut attempt = 0u32;
        loop {
            if sentinel.exists() {
                pb.finish_and_clear();
                bail!("__XGET_PAUSED__");
            }
            match self
                .pump(&mut done, total, &part, &pb, limiter.as_ref(), &sentinel)
                .await
            {
                Ok(()) => break,
                Err(e) => {
                    if e.to_string() == "__XGET_PAUSED__" {
                        pb.finish_and_clear();
                        return Err(e);
                    }
                    if attempt >= retries {
                        pb.finish_and_clear();
                        return Err(e);
                    }
                    done = std::fs::metadata(&part)
                        .map(|m| m.len())
                        .unwrap_or(done)
                        .min(total);
                    pb.set_position(done);
                    backoff(attempt).await;
                    attempt += 1;
                }
            }
        }

        let segs = serde_json::json!([{"start": 0, "end": total, "done": done}]);
        crate::engine::save_json(
            &meta,
            &serde_json::json!({"url": self.url, "total": total, "segments": segs}),
        );
        pb.finish_with_message(format!("s3 {} done", short_file(&target)));
        if done != total {
            bail!("s3 size mismatch: got {done} bytes, expected {total}");
        }
        std::fs::rename(&part, &target)
            .with_context(|| format!("cannot rename {} to {}", part.display(), target.display()))?;
        let _ = std::fs::remove_file(&meta);
        let _ = std::fs::remove_file(&sentinel);
        let secs = started.elapsed().as_secs_f64().max(0.001);
        Ok(EngineSummary {
            total_bytes: done,
            elapsed_secs: secs,
            avg_bps: done as f64 / secs,
            mirrors: vec![],
        })
    }
}

impl S3Input {
    async fn pump(
        &self,
        done: &mut u64,
        total: u64,
        part: &Path,
        pb: &indicatif::ProgressBar,
        limiter: Option<&crate::engine::Limiter>,
        sentinel: &Path,
    ) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part)?;
        while *done < total {
            if sentinel.exists() {
                bail!("__XGET_PAUSED__");
            }
            let want = (total - *done).min(CHUNK);
            let chunk = self.read_range(*done, want).await?;
            if chunk.is_empty() {
                bail!("s3 returned no bytes at offset {done} (expected {total})");
            }
            f.write_all(&chunk)?;
            *done += chunk.len() as u64;
            pb.inc(chunk.len() as u64);
            if let Some(l) = limiter {
                l.consume(chunk.len() as u64).await;
            }
        }
        f.flush()?;
        Ok(())
    }
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &str) -> Result<Vec<u8>> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).context("hmac init failed")?;
    m.update(data.as_bytes());
    Ok(m.finalize().into_bytes().to_vec())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        for b in seg.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(*b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2]))
        {
            out.push((h * 16 + l) as char);
            i += 3;
            continue;
        }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

fn hexval(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn sign_request(
    method: &str,
    url: &str,
    extra: &BTreeMap<String, String>,
    payload_hash: &str,
    cfg: &S3Config,
) -> Result<(String, String)> {
    use chrono::Utc;
    let now = Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let u = url::Url::parse(url).with_context(|| format!("bad endpoint/object URL: {url}"))?;
    let host = u.host_str().unwrap_or("").to_string();
    let mut headers = BTreeMap::new();
    headers.insert("host".to_string(), host);
    for (k, v) in extra {
        headers.insert(k.to_lowercase(), v.trim().to_string());
    }
    headers.insert("x-amz-content-sha256".to_string(), payload_hash.to_string());
    headers.insert("x-amz-date".to_string(), amz_date.clone());
    if let Some(t) = cfg.session_token.as_deref() {
        headers.insert("x-amz-security-token".to_string(), t.to_string());
    }
    let signed_list = headers.keys().cloned().collect::<Vec<_>>().join(";");
    let canonical_headers = headers
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let canonical_uri = encode_path(u.path());
    let canonical_req =
        format!("{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_list}\n{payload_hash}");
    let scope = format!("{date}/{}/s3/aws4_request", cfg.region);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_req.as_bytes())
    );
    let k_date = hmac_sha256(format!("AWS4{}", cfg.secret).as_bytes(), &date)?;
    let k_region = hmac_sha256(&k_date, &cfg.region)?;
    let k_service = hmac_sha256(&k_region, "s3")?;
    let k_sign = hmac_sha256(&k_service, "aws4_request")?;
    let sig = hex(&hmac_sha256(&k_sign, &to_sign)?);
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_list}, Signature={sig}",
        cfg.access
    );
    Ok((auth, amz_date))
}

fn short_file(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string_lossy().to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::engine::{DownloadParams, Operation, Output};

    #[test]
    fn parse_s3_url_shapes() {
        let p = S3Input::parse("s3://my-bucket/path/to/f.bin").unwrap();
        assert_eq!(
            (p.bucket.as_str(), p.key.as_str()),
            ("my-bucket", "path/to/f.bin")
        );
        assert!(S3Input::parse("https://example.com/f").is_err());
        assert!(S3Input::parse("s3://only-bucket").is_err());
        assert!(S3Input::parse("s3://b/").is_err());
    }

    #[test]
    fn sigv4_header_shape_and_signed_range() {
        let cfg = S3Config {
            endpoint: "https://s3.us-east-1.amazonaws.com".into(),
            region: "us-east-1".into(),
            access: "AKID".into(),
            secret: "SECRET".into(),
            session_token: None,
        };
        let mut extra = BTreeMap::new();
        extra.insert("range".to_string(), "bytes=0-1023".to_string());
        let (auth, date) = sign_request(
            "GET",
            "https://s3.us-east-1.amazonaws.com/b/k",
            &extra,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            &cfg,
        )
        .unwrap();
        assert!(
            auth.starts_with("AWS4-HMAC-SHA256 Credential=AKID/"),
            "{auth}"
        );
        assert!(
            auth.contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"),
            "{auth}"
        );
        assert!(auth.contains("Signature=") && auth.len() > 120);
        assert_eq!(date.len(), 16);
    }

    struct MockS3 {
        base: String,
    }

    impl MockS3 {
        async fn start(data: Vec<u8>) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let shared = std::sync::Arc::new(data.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else {
                        break;
                    };
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 65536];
                        while let Ok(n) = AsyncReadExt::read(&mut s, &mut buf).await {
                            if n == 0 {
                                break;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]).to_string();
                            let Some(head_end) = req.find("\r\n\r\n") else {
                                break;
                            };
                            let head = &req[..head_end];
                            let mut lines = head.lines();
                            let start = lines.next().unwrap_or("");
                            let mut hdrs = BTreeMap::new();
                            for l in lines {
                                if let Some((k, v)) = l.split_once(':') {
                                    hdrs.insert(k.trim().to_lowercase(), v.trim().to_string());
                                }
                            }
                            let authed = hdrs
                                .get("authorization")
                                .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256"));
                            let resp: String;
                            if !authed {
                                resp = "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: keep-alive\r\n\r\n".into();
                            } else if start.starts_with("HEAD") {
                                resp = format!(
                                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
                                    shared.len()
                                );
                            } else if let Some(range) = hdrs.get("range") {
                                let nums: Vec<u64> = range
                                    .trim_start_matches("bytes=")
                                    .split('-')
                                    .map(|x| x.parse().unwrap_or(0))
                                    .collect();
                                let (from, to) = (nums[0], nums[1].min(shared.len() as u64 - 1));
                                let body = &shared[from as usize..=to as usize];
                                resp = format!(
                                    "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {from}-{to}/{}\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
                                    shared.len(),
                                    body.len()
                                );
                                let _ = AsyncWriteExt::write_all(&mut s, resp.as_bytes()).await;
                                let _ = AsyncWriteExt::write_all(&mut s, body).await;
                                continue;
                            } else {
                                resp = format!(
                                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
                                    shared.len()
                                );
                                let _ = AsyncWriteExt::write_all(&mut s, resp.as_bytes()).await;
                                let _ = AsyncWriteExt::write_all(&mut s, &shared).await;
                                continue;
                            }
                            let _ = AsyncWriteExt::write_all(&mut s, resp.as_bytes()).await;
                        }
                    });
                }
            });
            Self { base }
        }
    }

    fn sample(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 13 % 251) as u8).collect()
    }

    #[tokio::test]
    async fn s3_size_range_download_against_mock() {
        let data = sample(400_000);
        let srv = MockS3::start(data.clone()).await;
        let input = S3Input::with_config("s3://b/f.bin".into(), S3Config::test(&srv.base));
        assert_eq!(input.size().await.unwrap(), Some(data.len() as u64));
        assert_eq!(
            input.read_range(1000, 4096).await.unwrap(),
            data[1000..5096]
        );

        let dir = std::env::temp_dir().join(format!("xget-s3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("f.bin");
        let op = Operation::Download(DownloadParams {
            retries: 2,
            ..Default::default()
        });
        input
            .download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);

        std::fs::remove_file(&target).unwrap();
        std::fs::write(part_path(&target), &data[..77_000]).unwrap();
        input
            .download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn s3_custom_endpoint_covers_gcs_and_minio() {
        let data = sample(10_000);
        let srv = MockS3::start(data.clone()).await;
        let mut cfg = S3Config::test(&srv.base);
        cfg.region = "eu".into();
        let input = S3Input::with_config("s3://bucket/obj.bin".into(), cfg);
        assert_eq!(input.size().await.unwrap(), Some(data.len() as u64));
        let chunk = input.read_range(0, 100).await.unwrap();
        assert_eq!(chunk, data[..100]);
    }
}
