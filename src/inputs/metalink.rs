use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::Event;

use crate::engine::{EngineSummary, Input, Operation, Output};
use crate::inputs::HttpInput;

const MAX_METALINK_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct MetalinkFile {
    pub name: String,
    pub size: Option<u64>,
    pub urls: Vec<String>,
    pub sha256: Option<String>,
    pub sha512: Option<String>,
}

pub fn parse_metalink(xml: &str) -> Result<MetalinkFile> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<String> = Vec::new();
    let mut files: Vec<Partial> = vec![Partial::default()];
    let mut pending_url_prio: Option<i64> = None;
    let mut pending_hash_type: Option<String> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_name(e.local_name());
                if name == "file" {
                    if files.last().is_some_and(|f| f.touched) {
                        files.push(Partial::default());
                    }
                    for (k, v) in attrs(&e) {
                        if k == "name" && !v.is_empty() {
                            files.last_mut().unwrap().name = Some(v);
                        }
                    }
                }
                if name == "url" {
                    pending_url_prio = None;
                    for (k, v) in attrs(&e) {
                        if k == "priority" || k == "preference" {
                            pending_url_prio = v.parse::<i64>().ok();
                        }
                    }
                }
                if name == "hash" {
                    pending_hash_type = None;
                    for (k, v) in attrs(&e) {
                        if k == "type" {
                            pending_hash_type = Some(v);
                        }
                    }
                }
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(e.local_name());
                if name == "file" {
                    for (k, v) in attrs(&e) {
                        if k == "name" && !v.is_empty() {
                            if files.last().is_some_and(|f| f.touched) {
                                files.push(Partial::default());
                            }
                            files.last_mut().unwrap().name = Some(v);
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let text = e.xml_content(XmlVersion::Implicit1_0).trim().to_string();
                if text.is_empty() {
                    buf.clear();
                    continue;
                }
                let cur = stack.last().cloned().unwrap_or_default();
                let file = files.last_mut().unwrap();
                match cur.as_str() {
                    "size" => {
                        if let Ok(n) = text.parse::<u64>() {
                            file.size = Some(n);
                        }
                    }
                    "url" => {
                        let l = text.to_lowercase();
                        if l.starts_with("http://") || l.starts_with("https://") {
                            file.urls.push((pending_url_prio.unwrap_or(999), text));
                        }
                        pending_url_prio = None;
                    }
                    "hash" => {
                        let t = pending_hash_type
                            .take()
                            .unwrap_or_default()
                            .to_lowercase()
                            .replace('-', "");
                        match t.as_str() {
                            "sha256" => file.sha256 = Some(text),
                            "sha512" => file.sha512 = Some(text),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                file.touched = true;
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("bad metalink XML: {e}"),
            _ => {}
        }
        buf.clear();
    }

    files
        .into_iter()
        .filter(|f| !f.urls.is_empty())
        .map(|mut f| {
            f.urls.sort();
            MetalinkFile {
                name: f.name.unwrap_or_else(|| "download.bin".into()),
                size: f.size,
                urls: f.urls.into_iter().map(|(_, u)| u).collect(),
                sha256: f.sha256,
                sha512: f.sha512,
            }
        })
        .next()
        .context("metalink has no file with http(s) URLs")
}

#[derive(Debug, Default)]
struct Partial {
    touched: bool,
    name: Option<String>,
    size: Option<u64>,
    urls: Vec<(i64, String)>,
    sha256: Option<String>,
    sha512: Option<String>,
}

fn local_name(name: quick_xml::name::LocalName<'_>) -> String {
    let s = name.as_ref().to_string();
    s.rsplit(':').next().unwrap_or(&s).to_string()
}

fn attrs(e: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for a in e.attributes() {
        let Ok(a) = a else { continue };
        let k = a.key.local_name().as_ref().to_string();
        let v = a
            .normalized_value(XmlVersion::Implicit1_0)
            .map(|c| c.into_owned())
            .unwrap_or_default();
        out.push((k, v));
    }
    out
}

pub struct MetalinkInput {
    pub url: String,
}

impl MetalinkInput {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }

    pub async fn load(&self) -> Result<MetalinkFile> {
        let xml = if Path::new(&self.url).exists() {
            let raw =
                std::fs::read(&self.url).with_context(|| format!("cannot read {}", self.url))?;
            if raw.len() > MAX_METALINK_BYTES {
                bail!("metalink too large ({} bytes)", raw.len());
            }
            String::from_utf8(raw).context("metalink is not UTF-8")?
        } else {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .build()
                .context("cannot create HTTP client")?;
            let raw = client
                .get(self.url.as_str())
                .send()
                .await
                .context("cannot fetch metalink")?
                .bytes()
                .await
                .context("cannot read metalink body")?;
            if raw.len() > MAX_METALINK_BYTES {
                bail!("metalink too large ({} bytes)", raw.len());
            }
            String::from_utf8(raw.to_vec()).context("metalink is not UTF-8")?
        };
        parse_metalink(&xml)
    }

    pub async fn download_metalink(
        &self,
        ml: &MetalinkFile,
        op: &Operation,
        out: &Output,
    ) -> Result<EngineSummary> {
        let (conns, limit, retries, extra_mirrors, allow_h3, auto_mirror, proxy) = match op {
            Operation::Download(p) => (
                p.connections,
                p.speed_limit_bps,
                p.retries,
                p.mirrors.clone(),
                p.allow_h3,
                p.auto_mirror,
                p.proxy.clone(),
            ),
            _ => bail!("metalink input needs Operation::Download"),
        };
        let mut all_urls = ml.urls.clone();
        all_urls.extend(extra_mirrors);
        let Some((first, _)) = all_urls.split_first() else {
            bail!("metalink has no URLs");
        };
        let _ = first;
        let mut last_err: Option<anyhow::Error> = None;
        for (idx, primary) in all_urls.iter().enumerate() {
            let mirrors: Vec<String> = all_urls
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .map(|(_, u)| u.clone())
                .collect();
            let http = HttpInput::new(primary.clone());
            let hop = Operation::Download(crate::engine::DownloadParams {
                connections: conns,
                speed_limit_bps: limit,
                retries,
                mirrors,
                allow_h3,
                auto_mirror,
                proxy: proxy.clone(),
            });
            match http.download(&hop, out).await {
                Ok(sum) => {
                    if let Some(expect) = ml.size
                        && sum.total_bytes != expect
                    {
                        bail!(
                            "metalink size mismatch: got {} bytes, expected {expect}",
                            sum.total_bytes
                        );
                    }
                    if let Some(expect) = ml.sha256.as_deref() {
                        let target = match out {
                            Output::File(p) => p.clone(),
                            _ => {
                                bail!("metalink input writes to Output::File only (use -o <PATH>)")
                            }
                        };
                        let got = sha256_file(&target)?;
                        if !got.eq_ignore_ascii_case(expect.trim()) {
                            bail!(
                                "metalink sha256 mismatch for {}:\n  got      {got}\n  expected {expect}",
                                target.display()
                            );
                        }
                    } else if let Some(expect) = ml.sha512.as_deref() {
                        let target = match out {
                            Output::File(p) => p.clone(),
                            _ => {
                                bail!("metalink input writes to Output::File only (use -o <PATH>)")
                            }
                        };
                        let got = sha512_file(&target)?;
                        if !got.eq_ignore_ascii_case(expect.trim()) {
                            bail!(
                                "metalink sha512 mismatch for {}:\n  got      {got}\n  expected {expect}",
                                target.display()
                            );
                        }
                    }
                    return Ok(sum);
                }
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("metalink has no URLs")))
    }
}

impl Input for MetalinkInput {
    fn label(&self) -> &'static str {
        "metalink"
    }

    async fn open(&self) -> Result<()> {
        let ml = self.load().await?;
        HttpInput::new(ml.urls.into_iter().next().context("metalink has no URLs")?)
            .open()
            .await
    }

    async fn size(&self) -> Result<Option<u64>> {
        let ml = self.load().await?;
        if let Some(n) = ml.size {
            return Ok(Some(n));
        }
        let Some(first) = ml.urls.into_iter().next() else {
            return Ok(None);
        };
        HttpInput::new(first).size().await
    }

    async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let ml = self.load().await?;
        let first = ml.urls.into_iter().next().context("metalink has no URLs")?;
        HttpInput::new(first).read_range(offset, len).await
    }

    async fn download(&self, op: &Operation, out: &Output) -> Result<EngineSummary> {
        let ml = self.load().await?;
        self.download_metalink(&ml, op, out).await
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f =
        std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = f.read(&mut buf).context("cannot hash file")?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn sha512_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha512};
    use std::io::Read;
    let mut f =
        std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut h = Sha512::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = f.read(&mut buf).context("cannot hash file")?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DownloadParams, Operation, Output};

    const V4: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="test.iso">
    <size>11</size>
    <hash type="sha-256">deadbeef</hash>
    <url location="pl" priority="1">https://m1.example/test.iso</url>
    <url location="de" priority="2">https://m2.example/test.iso</url>
    <url>ftp://f.example/test.iso</url>
  </file>
</metalink>"#;

    const V3: &str = r#"<?xml version="1.0"?>
<metalink version="3.0" xmlns="http://www.metalinker.org/">
  <files>
    <file name="old.bin">
      <size>5</size>
      <verification>
        <hash type="sha-256">abc123</hash>
      </verification>
      <resources>
        <url type="http" preference="10">https://a.example/old.bin</url>
        <url type="http" preference="20">https://b.example/old.bin</url>
      </resources>
    </file>
  </files>
</metalink>"#;

    #[test]
    fn parses_metalink_v4() {
        let ml = parse_metalink(V4).unwrap();
        assert_eq!(ml.name, "test.iso");
        assert_eq!(ml.size, Some(11));
        assert_eq!(
            ml.urls,
            vec!["https://m1.example/test.iso", "https://m2.example/test.iso"]
        );
        assert_eq!(ml.sha256.as_deref(), Some("deadbeef"));
    }

    #[test]
    fn parses_metalink_v3() {
        let ml = parse_metalink(V3).unwrap();
        assert_eq!(ml.name, "old.bin");
        assert_eq!(ml.size, Some(5));
        assert_eq!(
            ml.urls,
            vec!["https://a.example/old.bin", "https://b.example/old.bin"]
        );
        assert_eq!(ml.sha256.as_deref(), Some("abc123"));
    }

    #[test]
    fn rejects_metalink_without_urls() {
        assert!(parse_metalink("<metalink/>").is_err());
        assert!(parse_metalink("to nie xml <").is_err());
        assert!(parse_metalink(r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="x"><size>1</size></file></metalink>"#).is_err());
    }

    async fn start_file_server(data: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let shared = std::sync::Arc::new(data);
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
                            let (from, to) = (nums[0], nums[1].min(shared.len() as u64 - 1));
                            let body = &shared[from as usize..=to as usize];
                            let h = format!(
                                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {from}-{to}/{}\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: keep-alive\r\n\r\n",
                                shared.len(),
                                body.len()
                            );
                            let _ = AsyncWriteExt::write_all(&mut s, h.as_bytes()).await;
                            let _ = AsyncWriteExt::write_all(&mut s, body).await;
                        } else {
                            let h = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\naccept-ranges: bytes\r\nconnection: keep-alive\r\n\r\n",
                                shared.len()
                            );
                            let _ = AsyncWriteExt::write_all(&mut s, h.as_bytes()).await;
                            let _ = AsyncWriteExt::write_all(&mut s, &shared).await;
                        }
                    }
                });
            }
        });
        base
    }

    fn metalink_xml(name: &str, size: usize, sha256: &str, urls: &[String]) -> String {
        let mut xml = format!(
            r#"<?xml version="1.0"?><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="{name}"><size>{size}</size><hash type="sha-256">{sha256}</hash>"#
        );
        for (i, u) in urls.iter().enumerate() {
            xml.push_str(&format!(r#"<url priority="{}">{u}</url>"#, i + 1));
        }
        xml.push_str("</file></metalink>");
        xml
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[tokio::test]
    async fn downloads_from_first_mirror_and_verifies_hash() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let base = start_file_server(data.clone()).await;
        let digest = sha256_hex(&data);
        let xml = metalink_xml(
            "f.bin",
            data.len(),
            &digest,
            &[format!("{base}/f.bin"), format!("{base}/copy.bin")],
        );
        let dir = std::env::temp_dir().join(format!("xget-metalink-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.metalink"), &xml).unwrap();

        let input = MetalinkInput::new(dir.join("f.metalink").to_string_lossy().to_string());
        let ml = input.load().await.unwrap();
        assert_eq!(ml.name, "f.bin");
        assert_eq!(ml.urls.len(), 2);
        let op = Operation::Download(DownloadParams {
            retries: 2,
            ..Default::default()
        });
        let target = dir.join("f.bin");
        input
            .download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hash_mismatch_is_a_readable_error() {
        let data = b"tampered-bytes".to_vec();
        let base = start_file_server(data.clone()).await;
        let xml = metalink_xml(
            "f.bin",
            data.len(),
            "0000000000000000000000000000000000000000000000000000000000000000",
            &[format!("{base}/f.bin")],
        );
        let dir = std::env::temp_dir().join(format!("xget-metalink-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.metalink"), &xml).unwrap();

        let input = MetalinkInput::new(dir.join("f.metalink").to_string_lossy().to_string());
        let op = Operation::Download(DownloadParams {
            retries: 1,
            ..Default::default()
        });
        let err = input
            .download(&op, &Output::File(dir.join("f.bin")))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("sha256 mismatch"),
            "readable hash error: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
