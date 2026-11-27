
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub const APP_NAME: &str = "xget";

pub fn manifest_json(binary_path: &str) -> String {
    serde_json::json!({
        "name": APP_NAME,
        "description": "xget download hook (browser -> queue)",
        "path": binary_path,
        "type": "stdio",
        "allowed_extensions": ["xget@example"],
        "allowed_origins": ["chrome-extension://xget-hook/"]
    })
    .to_string()
}

pub fn manifest_path(browser: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let p = match browser.to_lowercase().as_str() {
        "firefox" | "mozilla" => home
            .join(".mozilla")
            .join("native-messaging-hosts")
            .join("xget.json"),
        "chrome" | "google-chrome" | "chromium" => home
            .join(".config")
            .join("google-chrome")
            .join("NativeMessagingHosts")
            .join("xget.json"),
        _ => return None,
    };
    Some(p)
}

pub fn install_manifest(browser: &str) -> Result<PathBuf> {
    let path = manifest_path(browser)
        .with_context(|| format!("unknown browser: {browser} (use firefox|chrome)"))?;
    let bin = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "xget".to_string());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    std::fs::write(&path, manifest_json(&bin))
        .with_context(|| format!("cannot write {}", path.display()))?;
    if matches!(
        browser.to_lowercase().as_str(),
        "chrome" | "google-chrome" | "chromium"
    ) && let Some(home) = dirs::home_dir()
    {
        let alt = home
            .join(".config")
            .join("chromium")
            .join("NativeMessagingHosts")
            .join("xget.json");
        if alt != path
            && let Some(parent) = alt.parent()
            && std::fs::create_dir_all(parent).is_ok()
        {
            let _ = std::fs::write(&alt, manifest_json(&bin));
        }
    }
    Ok(path)
}

pub fn parse_link_body(raw: &[u8]) -> Result<String> {
    let v: serde_json::Value =
        serde_json::from_slice(raw).context("POST /link needs JSON {\"url\": ...}")?;
    let url = v
        .get("url")
        .and_then(|u| u.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| "POST /link needs JSON {\"url\": ...}")?;
    validate_link_url(url)?;
    Ok(url.to_string())
}

fn validate_link_url(url: &str) -> Result<()> {
    let u = url::Url::parse(url).with_context(|| format!("invalid URL: {url}"))?;
    if u.scheme() != "http" && u.scheme() != "https" {
        bail!("only http(s) URLs supported: {url}");
    }
    Ok(())
}

fn file_name_from_url(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back().map(|x| x.to_string()))
                .filter(|n| !n.trim().is_empty())
        })
        .map(|n| {
            n.chars()
                .map(|c| {
                    if matches!(c, '/' | '\\' | '\0') {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>()
        })
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "download.bin".to_string())
}

pub fn enqueue_link(url: &str, output_dir: &Path) -> Result<u32> {
    validate_link_url(url)?;
    std::fs::create_dir_all(output_dir)
        .with_context(|| format!("cannot create {}", output_dir.display()))?;
    let mut out = output_dir.join(file_name_from_url(url));
    for i in 1..1000 {
        if !out.exists() {
            break;
        }
        out = output_dir.join(format!("{}.{}", file_name_from_url(url), i));
        let _ = i;
    }
    let mut store = crate::state::Store::load()?;
    let id = store.add(
        url.to_string(),
        out,
        crate::config::DEFAULT_CONNECTIONS,
        crate::state::Engine::Direct,
        Vec::new(),
        0,
        None,
        None,
    );
    store.save()?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn manifest_points_at_binary() {
        let m = manifest_json("/usr/bin/xget");
        assert!(m.contains("xget"));
        assert!(m.contains("/usr/bin/xget"));
        assert!(m.contains("stdio"));
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["name"], "xget");
    }

    #[test]
    fn manifest_paths_per_browser() {
        assert!(manifest_path("nope").is_none());
        let ff = manifest_path("firefox").unwrap();
        assert!(ff.to_string_lossy().contains(".mozilla"));
        let ch = manifest_path("chrome").unwrap();
        assert!(ch.to_string_lossy().contains("google-chrome"));
    }

    #[test]
    fn link_body_validation() {
        assert_eq!(
            parse_link_body(br#"{"url": "https://example.com/f.bin"}"#).unwrap(),
            "https://example.com/f.bin"
        );
        assert!(parse_link_body(br#"{"url": "ftp://h/f"}"#).is_err());
        assert!(parse_link_body(br#"{}"#).is_err());
        assert!(parse_link_body(br#"not json"#).is_err());
    }

    #[test]
    fn enqueue_registers_queued_record() {
        let _guard = env_lock().lock().unwrap();
        let dir = std::env::temp_dir().join(format!("xget-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state.json");
        let old = std::env::var("XGET_STATE").ok();
        unsafe { std::env::set_var("XGET_STATE", &state) };
        let id = enqueue_link("https://example.com/f.bin", &dir).unwrap();
        let store = crate::state::Store::load().unwrap();
        let rec = store.get(id).unwrap();
        assert_eq!(rec.url, "https://example.com/f.bin");
        assert_eq!(rec.status, crate::state::Status::Queued);
        unsafe {
            match old {
                Some(v) => std::env::set_var("XGET_STATE", v),
                None => std::env::remove_var("XGET_STATE"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn post_link_lands_in_queue() {
        let _guard = env_lock().lock().unwrap();
        let dir = std::env::temp_dir().join(format!("xget-hook-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state.json");
        let old = std::env::var("XGET_STATE").ok();
        unsafe { std::env::set_var("XGET_STATE", &state) };

        let app = crate::serve::router(dir.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();
        let post = |payload: serde_json::Value| {
            client
                .post(format!("http://{addr}/link"))
                .header("content-type", "application/json")
                .body(payload.to_string())
                .send()
        };
        let resp = post(serde_json::json!({"url": "https://example.com/hook.bin"}))
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let raw = resp.bytes().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(body["url"], "https://example.com/hook.bin");

        let store = crate::state::Store::load().unwrap();
        assert!(
            store
                .all()
                .iter()
                .any(|r| r.url == "https://example.com/hook.bin"),
            "POST /link must enqueue the URL"
        );
        let bad = post(serde_json::json!({"url": "ftp://h/f"})).await.unwrap();
        assert_eq!(bad.status().as_u16(), 400);

        unsafe {
            match old {
                Some(v) => std::env::set_var("XGET_STATE", v),
                None => std::env::remove_var("XGET_STATE"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
