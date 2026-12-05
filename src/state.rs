use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Direct,
    Torrent,
}

impl Engine {
    pub fn label(&self) -> &'static str {
        match self {
            Engine::Direct => "direct",
            Engine::Torrent => "torrent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Downloading => "active",
            Status::Paused => "paused",
            Status::Completed => "done",
            Status::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: u32,
    pub url: String,
    pub output: String,
    pub total_bytes: Option<u64>,
    pub downloaded: u64,
    pub status: Status,
    pub connections: usize,
    pub error: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub ytdlp: bool,
    #[serde(default)]
    pub kind: Engine,
    #[serde(default)]
    pub seed_minutes: u64,
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
    #[serde(default)]
    pub torrent_dir: Option<String>,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub auto_mirrors: Vec<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub link_selector: Option<String>,
}

impl Record {
    pub fn engine(&self) -> Engine {
        self.kind
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Db {
    next_id: u32,
    downloads: Vec<Record>,
}

impl Default for Db {
    fn default() -> Self {
        Self {
            next_id: 1,
            downloads: Vec::new(),
        }
    }
}

pub struct Store {
    path: PathBuf,
    db: Db,
}

pub fn state_path() -> PathBuf {
    if let Ok(v) = std::env::var("XGET_STATE")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v);
    }
    if let Some(dir) = dirs::data_dir() {
        return dir.join("xget").join("state.json");
    }
    PathBuf::from(".xget-state.json")
}

fn lock_path_for(state: &PathBuf) -> PathBuf {
    let mut s = state.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

fn acquire_state_lock(state: &PathBuf) -> Result<()> {
    let lock = lock_path_for(state);
    if let Some(parent) = state.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    for _ in 0..100 {
        if let Ok(md) = std::fs::metadata(&lock) {
            if let Ok(mtime) = md.modified() {
                if mtime.elapsed().map(|e| e.as_secs() > 30).unwrap_or(false) {
                    let _ = std::fs::remove_file(&lock);
                }
            }
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
        {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(e) => {
                return Err(e).with_context(|| format!("cannot create {}", lock.display()));
            }
        }
    }
    anyhow::bail!("state file is locked: {}", lock_path_for(state).display())
}

fn release_state_lock(state: &PathBuf) {
    let _ = std::fs::remove_file(lock_path_for(state));
}

impl Store {
    pub fn load() -> Result<Self> {
        Store::load_nolock()
    }

    fn load_nolock() -> Result<Self> {
        let path = state_path();
        if !path.exists() {
            return Ok(Self {
                path,
                db: Db::default(),
            });
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(Self {
                path,
                db: Db::default(),
            });
        }
        let mut value: serde_json::Value =
            serde_json::from_str(&raw).context("invalid state.json format")?;
        if let Some(dls) = value.get_mut("downloads").and_then(|v| v.as_array_mut()) {
            for r in dls.iter_mut() {
                let is_media = r
                    .get("kind")
                    .and_then(|k| k.as_str())
                    .is_some_and(|k| k.eq_ignore_ascii_case("media"))
                    || r.get("ytdlp").and_then(|v| v.as_bool()).unwrap_or(false);
                if is_media && let Some(obj) = r.as_object_mut() {
                    obj.insert(
                        "kind".to_string(),
                        serde_json::Value::String("direct".to_string()),
                    );
                }
            }
        }
        let mut db: Db = serde_json::from_value(value).context("invalid state.json format")?;
        for r in db.downloads.iter_mut() {
            if r.ytdlp {
                r.ytdlp = false;
                r.status = Status::Failed;
                r.error = Some(format!(
                    "this record is old media (page, e.g. YouTube): {} - xget downloads files and torrents, not pages; add a direct file URL",
                    r.url
                ));
            }
        }
        Ok(Self { path, db })
    }

    pub fn save(&self) -> Result<()> {
        let path = self.path.clone();
        acquire_state_lock(&path)?;
        let res = self.save_locked();
        release_state_lock(&path);
        res
    }

    fn save_locked(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create directory {}", parent.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let raw = serde_json::to_string_pretty(&self.db)?;
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .with_context(|| format!("cannot write {}", tmp.display()))?;
            f.write_all(raw.as_bytes())
                .with_context(|| format!("cannot write {}", tmp.display()))?;
            f.sync_all()
                .with_context(|| format!("cannot sync {}", tmp.display()))?;
            #[cfg(unix)]
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("cannot chmod {}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("cannot save {}", self.path.display()))?;
        if let Some(parent) = self.path.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        #[cfg(unix)]
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }

    pub fn update<R>(f: impl FnOnce(&mut Store) -> R) -> Result<R> {
        let path = state_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        acquire_state_lock(&path)?;
        let res = (|| -> Result<R> {
            let mut store = Store::load_nolock()?;
            let out = f(&mut store);
            store.save_locked()?;
            Ok(out)
        })();
        release_state_lock(&path);
        res
    }

    pub fn all(&self) -> &[Record] {
        &self.db.downloads
    }

    pub fn get(&self, id: u32) -> Option<&Record> {
        self.db.downloads.iter().find(|r| r.id == id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Record> {
        self.db.downloads.iter_mut().find(|r| r.id == id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        url: String,
        output: PathBuf,
        connections: usize,
        kind: Engine,
        mirrors: Vec<String>,
        seed_minutes: u64,
        torrent_files: Option<Vec<usize>>,
        torrent_dir: Option<PathBuf>,
    ) -> u32 {
        let id = self.db.next_id;
        self.db.next_id += 1;
        self.db.downloads.push(Record {
            id,
            url,
            output: output.to_string_lossy().to_string(),
            total_bytes: None,
            downloaded: 0,
            status: Status::Queued,
            connections,
            error: None,
            created_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            ytdlp: false,
            kind,
            seed_minutes,
            torrent_files,
            torrent_dir: torrent_dir.map(|p| p.to_string_lossy().to_string()),
            mirrors,
            auto_mirrors: Vec::new(),
            referer: None,
            link_selector: None,
        });
        id
    }

    pub fn remove(&mut self, id: u32) -> Option<Record> {
        let pos = self.db.downloads.iter().position(|r| r.id == id)?;
        Some(self.db.downloads.remove(pos))
    }
}
