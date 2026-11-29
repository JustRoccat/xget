
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream};
use tokio::net::{TcpListener, TcpStream};

use crate::downloader::{meta_path, part_path, pause_sentinel};
use crate::engine::{EngineSummary, Input, Operation, Output, backoff, total_style};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct FtpParts {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    pub path: String,
}

pub struct FtpInput {
    pub url: String,
}

impl FtpInput {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }

    pub fn parse(url: &str) -> Result<FtpParts> {
        let u = url::Url::parse(url).with_context(|| format!("invalid FTP URL: {url}"))?;
        if u.scheme() != "ftp" {
            bail!("not an ftp URL: {url}");
        }
        let host = u.host_str().unwrap_or("").to_string();
        if host.is_empty() {
            bail!("FTP URL has no host: {url}");
        }
        let port = u.port().unwrap_or(21);
        let user = if u.username().is_empty() {
            "anonymous".into()
        } else {
            u.username().into()
        };
        let pass = u.password().unwrap_or("anonymous@").to_string();
        let mut path = u.path().to_string();
        if path.is_empty() || path == "/" {
            bail!("FTP URL points at a directory, not a file: {url}");
        }
        path = percent_decode(&path);
        Ok(FtpParts {
            host,
            port,
            user,
            pass,
            path,
        })
    }

    fn opts_connections(op: &Operation) -> Result<(u32, Option<u64>)> {
        match op {
            Operation::Download(p) => Ok((p.retries, p.speed_limit_bps)),
            _ => bail!("ftp input needs Operation::Download"),
        }
    }

    fn target(out: &Output) -> Result<&Path> {
        match out {
            Output::File(p) => Ok(p),
            _ => bail!("ftp input writes to Output::File only (use -o <PATH>)"),
        }
    }
}

impl Input for FtpInput {
    fn label(&self) -> &'static str {
        "ftp"
    }

    async fn open(&self) -> Result<()> {
        let parts = Self::parse(&self.url)?;
        let mut ctrl = connect_control(&parts).await?;
        quit(&mut ctrl).await?;
        Ok(())
    }

    async fn size(&self) -> Result<Option<u64>> {
        let parts = Self::parse(&self.url)?;
        let mut ctrl = connect_control(&parts).await?;
        let size = ftp_size(&mut ctrl, &parts.path).await?;
        let _ = quit(&mut ctrl).await;
        Ok(size)
    }

    async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let parts = Self::parse(&self.url)?;
        let mut ctrl = connect_control(&parts).await?;
        let data = retr_range(&mut ctrl, &parts.path, offset, Some(len)).await;
        let _ = quit(&mut ctrl).await;
        data
    }

    async fn download(&self, op: &Operation, out: &Output) -> Result<EngineSummary> {
        let (retries, limit) = Self::opts_connections(op)?;
        let target = Self::target(out)?.to_path_buf();
        let parts = Self::parse(&self.url)?;
        let part = part_path(&target);
        let meta = meta_path(&target);
        let sentinel = pause_sentinel(&target);
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }

        let total = self.size().await.unwrap_or(None);
        let mut done = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if let Some(t) = total
            && done > t
        {
            let _ = std::fs::remove_file(&part);
            done = 0;
        }
        if let Some(t) = total
            && t == done
            && done > 0
            && target.exists()
        {
            let secs = 0.001;
            return Ok(EngineSummary {
                total_bytes: t,
                elapsed_secs: secs,
                avg_bps: t as f64 / secs,
                mirrors: vec![],
            });
        }

        let started = std::time::Instant::now();
        let pb = indicatif::ProgressBar::new(total.unwrap_or(0));
        pb.set_style(total_style());
        pb.set_message(format!("ftp {}", short_file(&target)));
        pb.set_position(done);
        let limiter = limit.map(crate::engine::Limiter::new);

        let mut attempt = 0u32;
        loop {
            if sentinel.exists() {
                pb.finish_and_clear();
                bail!("__XGET_PAUSED__");
            }
            match pump_once(&parts, &part, done, total, &pb, limiter.as_ref(), &sentinel).await {
                Ok(final_len) => {
                    done = final_len;
                    break;
                }
                Err(e) => {
                    if e.to_string() == "__XGET_PAUSED__" {
                        pb.finish_and_clear();
                        return Err(e);
                    }
                    let msg = e.to_string();
                    let fatal = msg.contains("(reply 530")
                        || msg.contains("(reply 550")
                        || msg.contains("login failed")
                        || msg.contains("USER refused")
                        || msg.contains("RETR refused")
                        || msg.contains("greeting refused");
                    if fatal {
                        pb.finish_and_clear();
                        return Err(e);
                    }
                    if attempt >= retries {
                        pb.finish_and_clear();
                        return Err(e);
                    }
                    done = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(done);
                    pb.set_position(done);
                    backoff(attempt).await;
                    attempt += 1;
                }
            }
        }

        let segs = serde_json::json!([{"start": 0, "end": total.unwrap_or(done), "done": done}]);
        crate::engine::save_json(
            &meta,
            &serde_json::json!({"url": self.url, "total": total, "segments": segs}),
        );
        pb.finish_with_message(format!("ftp {} done", short_file(&target)));

        if total.is_some_and(|t| done != t) {
            bail!(
                "ftp size mismatch: got {done} bytes, expected {}",
                total.unwrap()
            );
        }
        if part.exists() {
            std::fs::rename(&part, &target).with_context(|| {
                format!("cannot rename {} to {}", part.display(), target.display())
            })?;
        } else if done == 0 {
            std::fs::write(&target, b"")?;
        }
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

async fn pump_once(
    parts: &FtpParts,
    part: &Path,
    done: u64,
    total: Option<u64>,
    pb: &indicatif::ProgressBar,
    limiter: Option<&crate::engine::Limiter>,
    sentinel: &Path,
) -> Result<u64> {
    let mut ctrl = connect_control(parts).await?;
    let r = pump_stream(
        &mut ctrl,
        &parts.path,
        part,
        done,
        total,
        pb,
        limiter,
        sentinel,
    )
    .await;
    let _ = quit(&mut ctrl).await;
    r
}

#[allow(clippy::too_many_arguments)]
async fn pump_stream(
    ctrl: &mut BufStream<TcpStream>,
    path: &str,
    part: &Path,
    mut done: u64,
    total: Option<u64>,
    pb: &indicatif::ProgressBar,
    limiter: Option<&crate::engine::Limiter>,
    sentinel: &Path,
) -> Result<u64> {
    if let Some(t) = total {
        pb.set_length(t);
    }
    let data_addr = enter_pasv(ctrl).await?;
    let data = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(data_addr))
        .await
        .context("ftp data connect timed out")?
        .context("ftp data connect failed")?;
    if done > 0 {
        send(ctrl, &format!("REST {done}")).await?;
        let (code, _) = read_reply(ctrl).await?;
        if code != 350 {
            bail!("ftp server refused REST (reply {code})");
        }
    }
    send(ctrl, &format!("RETR {path}")).await?;
    let (code, _) = read_reply(ctrl).await?;
    if code != 150 && code != 125 {
        bail!("ftp RETR refused (reply {code})");
    }
    let mut f = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(part)
        .await?;
    use tokio::io::AsyncReadExt;
    let mut data = data;
    let mut buf = vec![0u8; 64 * 1024];
    let mut since_check = 0u64;
    loop {
        let n = data.read(&mut buf).await.context("ftp data read failed")?;
        if n == 0 {
            break;
        }
        if sentinel.exists() {
            bail!("__XGET_PAUSED__");
        }
        use tokio::io::AsyncWriteExt;
        f.write_all(&buf[..n]).await?;
        done += n as u64;
        pb.inc(n as u64);
        if let Some(l) = limiter {
            l.consume(n as u64).await;
        }
        since_check += 1;
        if since_check.is_multiple_of(32) && sentinel.exists() {
            bail!("__XGET_PAUSED__");
        }
    }
    f.flush().await?;
    let _ = tokio::time::timeout(Duration::from_secs(10), read_reply(ctrl)).await;
    Ok(done)
}


type Ctrl = BufStream<TcpStream>;

async fn connect_control(parts: &FtpParts) -> Result<Ctrl> {
    let addr = format!("{}:{}", parts.host, parts.port);
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .with_context(|| format!("ftp connect to {addr} timed out"))?
        .with_context(|| format!("cannot connect to ftp {addr}"))?;
    let mut ctrl = BufStream::new(stream);
    let (code, _) = read_reply(&mut ctrl).await.context("ftp greeting failed")?;
    if code != 220 {
        bail!("ftp greeting refused (reply {code})");
    }
    send(&mut ctrl, &format!("USER {}", parts.user)).await?;
    let (code, _) = read_reply(&mut ctrl).await?;
    if code == 331 {
        send(&mut ctrl, &format!("PASS {}", parts.pass)).await?;
        let (code, _) = read_reply(&mut ctrl).await?;
        if code != 230 {
            bail!("ftp login failed (reply {code})");
        }
    } else if code != 230 {
        bail!("ftp USER refused (reply {code})");
    }
    send(&mut ctrl, "TYPE I").await?;
    let (code, _) = read_reply(&mut ctrl).await?;
    if code != 200 {
        bail!("ftp TYPE I refused (reply {code})");
    }
    Ok(ctrl)
}

async fn ftp_size(ctrl: &mut Ctrl, path: &str) -> Result<Option<u64>> {
    send(ctrl, &format!("SIZE {path}")).await?;
    let (code, text) = read_reply(ctrl).await?;
    if code == 213 {
        let n = text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.trim().parse::<u64>().ok());
        return Ok(n);
    }
    Ok(None)
}

async fn enter_pasv(ctrl: &mut Ctrl) -> Result<SocketAddr> {
    send(ctrl, "PASV").await?;
    let (code, text) = read_reply(ctrl).await?;
    if code != 227 {
        bail!("ftp PASV refused (reply {code})");
    }
    parse_pasv(&text)
}

fn parse_pasv(text: &str) -> Result<SocketAddr> {
    let start = text.find('(').context("bad PASV reply")?;
    let end = text[start..]
        .find(')')
        .map(|i| start + i)
        .context("bad PASV reply")?;
    let nums: Vec<u16> = text[start + 1..end]
        .split(',')
        .map(|s| s.trim().parse::<u16>())
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| anyhow::anyhow!("bad PASV numbers: {text}"))?;
    if nums.len() != 6 {
        bail!("bad PASV numbers: {text}");
    }
    let ip = std::net::Ipv4Addr::new(nums[0] as u8, nums[1] as u8, nums[2] as u8, nums[3] as u8);
    let port = nums[4] * 256 + nums[5];
    Ok(SocketAddr::from((ip, port)))
}

async fn retr_range(ctrl: &mut Ctrl, path: &str, offset: u64, len: Option<u64>) -> Result<Vec<u8>> {
    let data_addr = enter_pasv(ctrl).await?;
    let data = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(data_addr))
        .await
        .context("ftp data connect timed out")?
        .context("ftp data connect failed")?;
    if offset > 0 {
        send(ctrl, &format!("REST {offset}")).await?;
        let (code, _) = read_reply(ctrl).await?;
        if code != 350 {
            bail!("ftp server refused REST (reply {code})");
        }
    }
    send(ctrl, &format!("RETR {path}")).await?;
    let (code, _) = read_reply(ctrl).await?;
    if code != 150 && code != 125 {
        bail!("ftp RETR refused (reply {code})");
    }
    use tokio::io::AsyncReadExt;
    let mut data = data;
    let mut out = Vec::new();
    match len {
        Some(n) => {
            out.reserve(n.min(1_048_576) as usize);
            let mut left = n;
            let mut buf = vec![0u8; 64 * 1024];
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                let mut got = 0;
                while got < want {
                    let n = data
                        .read(&mut buf[got..want])
                        .await
                        .context("ftp data read failed")?;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                if got == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..got]);
                left -= got as u64;
            }
        }
        None => {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = data.read(&mut buf).await.context("ftp data read failed")?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
        }
    }
    drop(data);
    let _ = tokio::time::timeout(Duration::from_secs(5), read_reply(ctrl)).await;
    Ok(out)
}

async fn send(ctrl: &mut Ctrl, cmd: &str) -> Result<()> {
    ctrl.write_all(format!("{cmd}\r\n").as_bytes())
        .await
        .context("ftp write failed")?;
    ctrl.flush().await.context("ftp flush failed")?;
    Ok(())
}

async fn read_reply(ctrl: &mut Ctrl) -> Result<(u16, String)> {
    let mut first = String::new();
    ctrl.read_line(&mut first)
        .await
        .context("ftp read failed")?;
    if first.len() < 4 {
        bail!("bad ftp reply: {first:?}");
    }
    let code: u16 = first[..3]
        .parse()
        .map_err(|_| anyhow::anyhow!("bad ftp reply: {first:?}"))?;
    let mut full = first.clone();
    if first.as_bytes().get(3) == Some(&b'-') {
        loop {
            let mut line = String::new();
            ctrl.read_line(&mut line).await.context("ftp read failed")?;
            full.push_str(&line);
            if line.len() >= 4
                && line[..3].parse::<u16>().is_ok_and(|c| c == code)
                && line.as_bytes()[3] == b' '
            {
                break;
            }
            if full.len() > 64 * 1024 {
                bail!("ftp reply too long");
            }
        }
    }
    Ok((code, full.trim().to_string()))
}

async fn quit(ctrl: &mut Ctrl) -> Result<()> {
    send(ctrl, "QUIT").await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), read_reply(ctrl)).await;
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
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

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn short_file(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string_lossy().to_string())
}

#[allow(dead_code)]
fn _use_listener_in_non_test() -> Option<TcpListener> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DownloadParams, Operation, Output};

    #[test]
    fn parse_ftp_url_defaults_and_auth() {
        let p = FtpInput::parse("ftp://example.com/pub/file.iso").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port, p.user.as_str()),
            ("example.com", 21, "anonymous")
        );
        assert_eq!(p.path, "/pub/file.iso");
        let p = FtpInput::parse("ftp://bob:sekret@example.com:2121/f.bin").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("example.com", 2121));
        assert_eq!((p.user.as_str(), p.pass.as_str()), ("bob", "sekret"));
        assert_eq!(p.path, "/f.bin");
    }

    #[test]
    fn parse_ftp_url_rejects_non_file() {
        assert!(FtpInput::parse("https://example.com/f.bin").is_err());
        assert!(FtpInput::parse("ftp://example.com/").is_err());
        assert!(FtpInput::parse("ftp://example.com").is_err());
        assert!(FtpInput::parse("ftp://:21/").is_err());
    }

    struct MockFtp {
        addr: SocketAddr,
    }

    impl MockFtp {
        async fn start(data: Vec<u8>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let shared = std::sync::Arc::new(data.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let shared = shared.clone();
                    tokio::spawn(async move { handle_ctrl(stream, &shared).await });
                }
            });
            Self { addr }
        }

        fn url(&self, path: &str) -> String {
            format!("ftp://{}/{}", self.addr, path.trim_start_matches('/'))
        }
    }

    async fn handle_ctrl(stream: TcpStream, data: &[u8]) {
        let mut ctrl = BufStream::new(stream);
        let _ = ctrl.write_all(b"220 mock ftp ready\r\n").await;
        let _ = ctrl.flush().await;
        let mut rest: u64 = 0;
        let mut pasv: Option<TcpListener> = None;
        let mut line = String::new();
        loop {
            line.clear();
            let n = ctrl.read_line(&mut line).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            let cmd = line.trim().to_string();
            let up = cmd.to_ascii_uppercase();
            if up.starts_with("USER") || up.starts_with("PASS") {
                let _ = ctrl.write_all(b"230 logged in\r\n").await;
            } else if up.starts_with("TYPE") {
                let _ = ctrl.write_all(b"200 type ok\r\n").await;
            } else if up.starts_with("SYST") {
                let _ = ctrl.write_all(b"215 UNIX mock\r\n").await;
            } else if up.starts_with("PASV") {
                let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let p = dl.local_addr().unwrap().port();
                pasv = Some(dl);
                let msg = format!("227 ok (127,0,0,1,{}, {})\r\n", p / 256, p % 256);
                let _ = ctrl.write_all(msg.as_bytes()).await;
            } else if up.starts_with("SIZE") {
                let msg = format!("213 {}\r\n", data.len());
                let _ = ctrl.write_all(msg.as_bytes()).await;
            } else if up.starts_with("REST") {
                rest = cmd
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let _ = ctrl.write_all(b"350 rest ok\r\n").await;
            } else if up.starts_with("RETR") {
                let _ = ctrl.write_all(b"150 sending\r\n").await;
                let _ = ctrl.flush().await;
                if let Some(dl) = pasv.take()
                    && let Ok((mut ds, _)) = dl.accept().await
                {
                    let from = rest.min(data.len() as u64) as usize;
                    let _ = ds.write_all(&data[from..]).await;
                }
                rest = 0;
                let _ = ctrl.write_all(b"226 done\r\n").await;
            } else if up.starts_with("QUIT") {
                let _ = ctrl.write_all(b"221 bye\r\n").await;
                let _ = ctrl.flush().await;
                break;
            } else {
                let _ = ctrl.write_all(b"200 ok\r\n").await;
            }
            let _ = ctrl.flush().await;
        }
    }

    fn sample_bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[tokio::test]
    async fn ftp_size_and_range_against_mock() {
        let data = sample_bytes(300_000);
        let srv = MockFtp::start(data.clone()).await;
        let input = FtpInput::new(srv.url("/pub/f.bin"));
        assert_eq!(input.size().await.unwrap(), Some(data.len() as u64));
        let chunk = input.read_range(10_000, 5_000).await.unwrap();
        assert_eq!(chunk, data[10_000..15_000]);
        let tail = input
            .read_range(data.len() as u64 - 100, 100)
            .await
            .unwrap();
        assert_eq!(tail, data[data.len() - 100..]);
    }

    #[tokio::test]
    async fn ftp_download_and_resume_against_mock() {
        let data = sample_bytes(500_000);
        let srv = MockFtp::start(data.clone()).await;
        let dir = std::env::temp_dir().join(format!("xget-ftp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("f.bin");
        let input = FtpInput::new(srv.url("/f.bin"));
        let op = Operation::Download(DownloadParams {
            retries: 3,
            ..Default::default()
});
        input
            .download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);

        std::fs::remove_file(&target).unwrap();
        let part = part_path(&target);
        std::fs::write(&part, &data[..100_000]).unwrap();
        input
            .download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
