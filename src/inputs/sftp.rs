#[cfg(test)]
use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::downloader::{meta_path, part_path, pause_sentinel};
use crate::engine::{EngineSummary, Input, Operation, Output, backoff, total_style};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHUNK: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct SftpParts {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: Option<String>,
    pub key: Option<PathBuf>,
    pub path: String,
}

trait SftpStore: Send + Sync {
    fn file_size(&self, path: &str) -> Result<Option<u64>>;
    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>>;
}

struct Ssh2Store {
    host: String,
    port: u16,
    user: String,
    pass: Option<String>,
    key: Option<PathBuf>,
}

impl Ssh2Store {
    fn session(&self) -> Result<ssh2::Session> {
        check_ssh_host(&self.host, self.port)?;
        let addr: SocketAddr = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .with_context(|| format!("cannot resolve sftp host {}", self.host))?
            .next()
            .with_context(|| format!("cannot resolve sftp host {}", self.host))?;
        let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .with_context(|| format!("cannot connect to sftp {addr}"))?;
        tcp.set_read_timeout(Some(Duration::from_secs(30))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(30))).ok();
        let mut sess = ssh2::Session::new().context("cannot create ssh session")?;
        sess.set_tcp_stream(tcp);
        sess.handshake().context("ssh handshake failed")?;
        if let Some(pw) = self.pass.as_deref() {
            let _ = sess.userauth_password(&self.user, pw);
        }
        if !sess.authenticated()
            && let Some(k) = self.key.as_deref()
        {
            let _ = sess.userauth_pubkey_file(&self.user, None, k, self.pass.as_deref());
        }
        if !sess.authenticated() {
            for cand in default_keys(&dirs_home()) {
                if self.key.as_ref().is_some_and(|k| k == &cand) {
                    continue;
                }
                if cand.exists()
                    && sess
                        .userauth_pubkey_file(&self.user, None, &cand, None)
                        .is_ok()
                    && sess.authenticated()
                {
                    break;
                }
            }
        }
        if !sess.authenticated() && sess.userauth_agent(&self.user).is_ok() {}
        if !sess.authenticated() {
            bail!(
                "sftp auth failed for {}@{} (need password in URL, key in ~/.ssh, or ssh-agent)",
                self.user,
                self.host
            );
        }
        Ok(sess)
    }

    fn with_sftp<T>(&self, f: impl FnOnce(ssh2::Sftp) -> Result<T>) -> Result<T> {
        let sess = self.session()?;
        let sftp = sess.sftp().context("cannot open sftp subsystem")?;
        f(sftp)
    }
}

impl SftpStore for Ssh2Store {
    fn file_size(&self, path: &str) -> Result<Option<u64>> {
        self.with_sftp(|s| match s.stat(Path::new(path)) {
            Ok(st) => Ok(st.size),
            Err(_) => Ok(None),
        })
    }

    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.with_sftp(|s| {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = s
                .open(Path::new(path))
                .with_context(|| format!("cannot open sftp file {path}"))?;
            f.seek(SeekFrom::Start(offset))
                .context("sftp seek failed")?;
            let mut out = Vec::with_capacity(len.min(CHUNK) as usize);
            let mut left = len;
            let mut buf = vec![0u8; 64 * 1024];
            while left > 0 {
                let want = left.min(buf.len() as u64) as usize;
                let mut got = 0;
                while got < want {
                    match f.read(&mut buf[got..want]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(e) => bail!("sftp read failed: {e}"),
                    }
                }
                if got == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..got]);
                left -= got as u64;
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
struct MockStore {
    files: Mutex<HashMap<String, Vec<u8>>>,
}

#[cfg(test)]
impl MockStore {
    fn new(files: &[(&str, Vec<u8>)]) -> Self {
        Self {
            files: Mutex::new(
                files
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            ),
        }
    }
}

#[cfg(test)]
impl SftpStore for MockStore {
    fn file_size(&self, path: &str) -> Result<Option<u64>> {
        Ok(self.files.lock().unwrap().get(path).map(|b| b.len() as u64))
    }

    fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let files = self.files.lock().unwrap();
        let data = files
            .get(path)
            .with_context(|| format!("no such mock file {path}"))?;
        let from = offset.min(data.len() as u64) as usize;
        let to = (offset + len).min(data.len() as u64) as usize;
        Ok(data[from..to].to_vec())
    }
}

pub struct SftpInput {
    pub url: String,
    store: Arc<dyn SftpStore>,
}

impl SftpInput {
    pub fn new(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        let parts = Self::parse(&url)?;
        let store: Arc<dyn SftpStore> = Arc::new(Ssh2Store {
            host: parts.host,
            port: parts.port,
            user: parts.user,
            pass: parts.pass,
            key: parts.key,
        });
        Ok(Self { url, store })
    }

    #[cfg(test)]
    fn with_store(url: String, store: Arc<dyn SftpStore>) -> Self {
        Self { url, store }
    }

    pub fn parse(url: &str) -> Result<SftpParts> {
        let u = url::Url::parse(url).with_context(|| format!("invalid SFTP URL: {url}"))?;
        if u.scheme() != "sftp" {
            bail!("not an sftp URL: {url}");
        }
        let host = u.host_str().unwrap_or("").to_string();
        if host.is_empty() {
            bail!("SFTP URL has no host: {url}");
        }
        let port = u.port().unwrap_or(22);
        let user = if u.username().is_empty() {
            current_user()
        } else {
            u.username().to_string()
        };
        let pass = u.password().map(|s| s.to_string());
        let mut path = u.path().to_string();
        if path.is_empty() || path == "/" {
            bail!("SFTP URL points at a directory, not a file: {url}");
        }
        path = crate::util::percent_decode(&path);
        let home = dirs_home();
        let key = default_keys(&home).into_iter().next();
        Ok(SftpParts {
            host,
            port,
            user,
            pass,
            key,
            path,
        })
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(Arc<dyn SftpStore>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(store))
            .await
            .context("sftp worker failed")?
    }
}

impl Input for SftpInput {
    fn label(&self) -> &'static str {
        "sftp"
    }

    async fn open(&self) -> Result<()> {
        let parts = Self::parse(&self.url)?;
        self.blocking(move |s| s.file_size(&parts.path).map(|_| ()))
            .await
    }

    async fn size(&self) -> Result<Option<u64>> {
        let parts = Self::parse(&self.url)?;
        self.blocking(move |s| s.file_size(&parts.path)).await
    }

    async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let parts = Self::parse(&self.url)?;
        self.blocking(move |s| s.read_range(&parts.path, offset, len))
            .await
    }

    async fn download(&self, op: &Operation, out: &Output) -> Result<EngineSummary> {
        let (retries, limit) = match op {
            Operation::Download(p) => (p.retries, p.speed_limit_bps),
            _ => bail!("sftp input needs Operation::Download"),
        };
        let target = match out {
            Output::File(p) => p.clone(),
            _ => bail!("sftp input writes to Output::File only (use -o <PATH>)"),
        };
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

        let total = self.size().await?;
        if total.is_none() {
            bail!("sftp file not found: {}", parts.path);
        }
        let total = total.unwrap();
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
        pb.set_message(format!("sftp {}", crate::util::short_name(&target)));
        pb.set_position(done);
        let limiter = limit.map(crate::engine::Limiter::new);

        let mut attempt = 0u32;
        loop {
            if sentinel.exists() {
                pb.finish_and_clear();
                bail!("__XGET_PAUSED__");
            }
            match self
                .pump(&part, &mut done, total, &pb, limiter.as_ref(), &sentinel)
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
        pb.finish_with_message(format!("sftp {} done", crate::util::short_name(&target)));
        if done != total {
            bail!("sftp size mismatch: got {done} bytes, expected {total}");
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

impl SftpInput {
    async fn pump(
        &self,
        part: &Path,
        done: &mut u64,
        total: u64,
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
                bail!("sftp server returned no bytes at offset {done} (expected {total})");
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

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "root".into())
}

fn default_keys(home: &Option<PathBuf>) -> Vec<PathBuf> {
    let Some(h) = home else { return vec![] };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|k| h.join(".ssh").join(k))
        .collect()
}

fn known_hosts_path() -> Option<PathBuf> {
    dirs_home().map(|h| h.join(".ssh").join("known_hosts"))
}

fn host_known(host: &str, port: u16, text: &str) -> bool {
    let bracketed = format!("[{host}]:{port}");
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(first) = line.split_whitespace().next() else {
            continue;
        };
        if first.starts_with('|') {
            continue;
        }
        for entry in first.split(',') {
            if entry == host || entry == bracketed {
                return true;
            }
        }
    }
    false
}

fn check_ssh_host(host: &str, port: u16) -> Result<()> {
    let strict = std::env::var("XGET_SSH_STRICT").is_ok_and(|v| v == "1");
    let Some(path) = known_hosts_path() else {
        return Ok(());
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        eprintln!(
            "warning: unknown SSH host key for {host} (no {})",
            path.display()
        );
        if strict {
            bail!("unknown SSH host key for {host} (XGET_SSH_STRICT=1)");
        }
        return Ok(());
    };
    if !host_known(host, port, &raw) {
        eprintln!(
            "warning: unknown SSH host key for {host} (not in {})",
            path.display()
        );
        if strict {
            bail!("unknown SSH host key for {host} (XGET_SSH_STRICT=1)");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DownloadParams, Operation, Output};

    #[test]
    fn parse_sftp_url_auth_and_defaults() {
        let p = SftpInput::parse("sftp://example.com/home/u/f.bin").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("example.com", 22));
        assert_eq!(p.path, "/home/u/f.bin");
        let p = SftpInput::parse("sftp://bob:sekret@example.com:2222/f.bin").unwrap();
        assert_eq!((p.user.as_str(), p.port), ("bob", 2222));
        assert_eq!(p.pass.as_deref(), Some("sekret"));
        assert!(SftpInput::parse("https://example.com/f").is_err());
        assert!(SftpInput::parse("sftp://example.com/").is_err());
    }

    #[test]
    fn default_keys_prefer_ed25519() {
        let keys = default_keys(&Some(PathBuf::from("/home/u")));
        assert_eq!(
            keys,
            vec![
                PathBuf::from("/home/u/.ssh/id_ed25519"),
                PathBuf::from("/home/u/.ssh/id_ecdsa"),
                PathBuf::from("/home/u/.ssh/id_rsa"),
            ]
        );
        assert!(default_keys(&None).is_empty());
    }

    #[test]
    fn known_hosts_matches_plain_and_bracketed() {
        let text = "example.com ssh-ed25519 AAAA\n[example.com]:2222 ssh-ed25519 BBBB\n# comment\n";
        assert!(host_known("example.com", 22, text));
        assert!(host_known("example.com", 2222, text));
        assert!(!host_known("other.com", 22, text));
    }

    fn mock_input(url: &str, files: &[(&str, Vec<u8>)]) -> SftpInput {
        SftpInput::with_store(url.to_string(), Arc::new(MockStore::new(files)))
    }

    fn sample(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[tokio::test]
    async fn sftp_size_and_range_against_mock() {
        let data = sample(100_000);
        let input = mock_input("sftp://h/data/f.bin", &[("/data/f.bin", data.clone())]);
        assert_eq!(input.size().await.unwrap(), Some(data.len() as u64));
        assert_eq!(input.read_range(1000, 500).await.unwrap(), data[1000..1500]);
        assert!(
            mock_input("sftp://h/nope", &[])
                .size()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn sftp_download_and_resume_against_mock() {
        let data = sample(300_000);
        let dir = std::env::temp_dir().join(format!("xget-sftp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("f.bin");
        let mk = || mock_input("sftp://h/f.bin", &[("/f.bin", data.clone())]);
        let op = Operation::Download(DownloadParams {
            retries: 2,
            ..Default::default()
        });
        mk().download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);

        std::fs::remove_file(&target).unwrap();
        std::fs::write(part_path(&target), &data[..50_000]).unwrap();
        mk().download(&op, &Output::File(target.clone()))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sftp_missing_file_is_readable_error() {
        let input = mock_input("sftp://h/gone.bin", &[]);
        let dir = std::env::temp_dir().join(format!("xget-sftp-err-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("gone.bin");
        let op = Operation::Download(DownloadParams::default());
        let err = input
            .download(&op, &Output::File(target))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "readable error: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
