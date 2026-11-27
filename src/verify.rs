
use std::path::Path;

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Default)]
pub struct VerifyRequest {
    pub sha256: Option<String>,
    pub blake3: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VerifyResult {
    pub size: u64,
    pub sha256: String,
    pub blake3: String,
    pub checked: Vec<String>,
}

pub fn verify_file(path: &Path, req: &VerifyRequest) -> Result<VerifyResult> {
    use std::io::Read;
    let mut f =
        std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut sha = sha2::Sha256::new();
    use sha2::Digest;
    let mut b3 = blake3::Hasher::new();
    let mut size = 0u64;
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        b3.update(&buf[..n]);
        size += n as u64;
    }
    let got_sha = sha
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let got_b3 = b3.finalize().to_hex().to_string();
    let mut checked = Vec::new();
    if let Some(expect) = req.sha256.as_deref() {
        let expect = first_token(expect);
        if !got_sha.eq_ignore_ascii_case(&expect) {
            bail!(
                "sha256 mismatch for {}:\n  got      {got_sha}\n  expected {expect}",
                path.display()
            );
        }
        checked.push("sha256".into());
    }
    if let Some(expect) = req.blake3.as_deref() {
        let expect = first_token(expect);
        if !got_b3.eq_ignore_ascii_case(&expect) {
            bail!(
                "blake3 mismatch for {}:\n  got      {got_b3}\n  expected {expect}",
                path.display()
            );
        }
        checked.push("blake3".into());
    }
    Ok(VerifyResult {
        size,
        sha256: got_sha,
        blake3: got_b3,
        checked,
    })
}

fn first_token(s: &str) -> String {
    s.split_whitespace().next().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(content: &[u8]) -> (TempGuard, PathBuf) {
        let p = std::env::temp_dir().join(format!(
            "xget-verify-{}-{}.bin",
            std::process::id(),
            content.len()
        ));
        std::fs::write(&p, content).unwrap();
        (TempGuard(p.clone()), p)
    }

    struct TempGuard(std::path::PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn known_sha256_vector() {
        let (_g, p) = tmp(b"abc");
        let r = verify_file(&p, &VerifyRequest::default()).unwrap();
        assert_eq!(r.size, 3);
        assert_eq!(
            r.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(r.checked.is_empty());
    }

    #[test]
    fn matching_hash_passes_and_mismatch_is_readable() {
        let data = vec![7u8; 10_000];
        let (_g, p) = tmp(&data);
        let plain = verify_file(&p, &VerifyRequest::default()).unwrap();
        let ok = verify_file(
            &p,
            &VerifyRequest {
                sha256: Some(plain.sha256.clone()),
                blake3: Some(plain.blake3.clone()),
            },
        )
        .unwrap();
        assert_eq!(ok.checked, vec!["sha256".to_string(), "blake3".to_string()]);
        verify_file(
            &p,
            &VerifyRequest {
                sha256: Some(format!("{}  plik.bin", plain.sha256)),
                ..Default::default()
            },
        )
        .unwrap();
        let err = verify_file(
            &p,
            &VerifyRequest {
                sha256: Some("0".repeat(64)),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("sha256 mismatch"),
            "readable error: {err}"
        );
        let err = verify_file(
            &p,
            &VerifyRequest {
                blake3: Some("0".repeat(64)),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("blake3 mismatch"),
            "readable error: {err}"
        );
    }

    #[test]
    fn missing_file_is_readable_error() {
        let err = verify_file(
            Path::new("/definitely/not/here.bin"),
            &VerifyRequest::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("cannot open"),
            "readable error: {err}"
        );
    }
}
