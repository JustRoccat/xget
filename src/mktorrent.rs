use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};

type CollectedFiles = (String, Vec<(Vec<String>, PathBuf, u64)>);

#[derive(Debug, Clone, Default)]
pub struct BuildOptions {
    pub trackers: Vec<String>,
    pub name: Option<String>,
    pub piece_len: Option<usize>,
}

pub fn parse_piece_size(s: &str) -> Result<usize> {
    let t = s.trim().to_lowercase().replace([' ', '_'], "");
    if t.is_empty() {
        bail!("empty --piece size (examples: 256K, 1M, 524288)");
    }
    let (num, mult): (&str, u64) = if let Some(x) = t.strip_suffix("kib") {
        (x, 1024)
    } else if let Some(x) = t.strip_suffix("mib") {
        (x, 1024 * 1024)
    } else if let Some(x) = t.strip_suffix("gib") {
        (x, 1024 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix("kb") {
        (x, 1024)
    } else if let Some(x) = t.strip_suffix("mb") {
        (x, 1024 * 1024)
    } else if let Some(x) = t.strip_suffix("gb") {
        (x, 1024 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('k') {
        (x, 1024)
    } else if let Some(x) = t.strip_suffix('m') {
        (x, 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('g') {
        (x, 1024 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('b') {
        (x, 1)
    } else {
        (t.as_str(), 1)
    };
    let n: u64 = num
        .parse()
        .with_context(|| format!("invalid --piece size: '{s}' (examples: 256K, 1M)"))?;
    let bytes = n.saturating_mul(mult);
    if bytes < 16 * 1024 {
        bail!("--piece size too small (min 16K): '{s}'");
    }
    if bytes > 16 * 1024 * 1024 {
        bail!("--piece size too large (max 16M): '{s}'");
    }
    Ok(bytes as usize)
}

pub fn default_piece_len(total: u64) -> usize {
    if total > 2 * 1024 * 1024 * 1024 {
        2 * 1024 * 1024
    } else if total > 512 * 1024 * 1024 {
        1024 * 1024
    } else {
        256 * 1024
    }
}

fn enc_int(v: i64, out: &mut Vec<u8>) {
    out.extend_from_slice(format!("i{v}e").as_bytes());
}

fn enc_bytes(b: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(format!("{}:", b.len()).as_bytes());
    out.extend_from_slice(b);
}

fn enc_str(s: &str, out: &mut Vec<u8>) {
    enc_bytes(s.as_bytes(), out);
}

fn enc_list(items: &[Vec<u8>], out: &mut Vec<u8>) {
    out.push(b'l');
    for it in items {
        out.extend_from_slice(it);
    }
    out.push(b'e');
}

fn enc_dict(pairs: &mut Vec<(Vec<u8>, Vec<u8>)>, out: &mut Vec<u8>) {
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    out.push(b'd');
    for (k, v) in pairs {
        enc_bytes(k, out);
        out.extend_from_slice(v);
    }
    out.push(b'e');
}

fn bstr(s: &str) -> Vec<u8> {
    let mut v = Vec::new();
    enc_str(s, &mut v);
    v
}

fn bint(v: i64) -> Vec<u8> {
    let mut o = Vec::new();
    enc_int(v, &mut o);
    o
}

fn collect_files(source: &Path) -> Result<CollectedFiles> {
    if source.is_file() {
        let meta = std::fs::metadata(source)
            .with_context(|| format!("cannot read {}", source.display()))?;
        let fname = source
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "file".to_string());
        return Ok((
            fname.clone(),
            vec![(vec![fname], source.to_path_buf(), meta.len())],
        ));
    }
    if source.is_dir() {
        let mut files: Vec<(Vec<String>, PathBuf, u64)> = Vec::new();
        let mut stack = vec![source.to_path_buf()];
        while let Some(d) = stack.pop() {
            let mut entries: Vec<PathBuf> = Vec::new();
            for e in std::fs::read_dir(&d)
                .with_context(|| format!("cannot read directory {}", d.display()))?
                .flatten()
            {
                entries.push(e.path());
            }
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    let rel = p.strip_prefix(source).unwrap_or(&p);
                    let comps: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if comps.is_empty() {
                        continue;
                    }
                    let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    files.push((comps, p, len));
                }
            }
        }
        if files.is_empty() {
            bail!("directory has no files: {}", source.display());
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        return Ok((
            source
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "torrent".to_string()),
            files,
        ));
    }
    bail!("no such file or directory: {}", source.display())
}

pub fn build_torrent_bytes(source: &Path, opts: &BuildOptions) -> Result<(Vec<u8>, String, u64)> {
    let (default_name, files) = collect_files(source)?;
    let name = opts
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_name);
    if name.contains('/') || name.contains('\\') || name.is_empty() {
        bail!("invalid --name (must be a plain file name): '{name}'");
    }
    let total: u64 = files.iter().map(|(_, _, l)| *l).sum();
    if total == 0 {
        bail!("nothing to pack (total size is 0): {}", source.display());
    }
    let piece_len = opts.piece_len.unwrap_or_else(|| default_piece_len(total));
    if !(16 * 1024..=16 * 1024 * 1024).contains(&piece_len) {
        bail!("piece length out of range (16K-16M)");
    }
    let mut pieces: Vec<u8> = Vec::new();
    let mut buf: Vec<u8> = Vec::with_capacity(piece_len);
    let flush_piece = |chunk: &[u8], pieces: &mut Vec<u8>| {
        let mut h = Sha1::new();
        h.update(chunk);
        pieces.extend_from_slice(&h.finalize());
    };
    for (_, path, _) in &files {
        let data =
            std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut off = 0;
        while off < data.len() {
            let want = (piece_len - buf.len()).min(data.len() - off);
            buf.extend_from_slice(&data[off..off + want]);
            off += want;
            if buf.len() == piece_len {
                flush_piece(&buf, &mut pieces);
                buf.clear();
            }
        }
    }
    if !buf.is_empty() {
        flush_piece(&buf, &mut pieces);
    }
    let single = files.len() == 1 && source.is_file();
    let mut info_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    if single {
        let mut v = Vec::new();
        enc_int(files[0].2 as i64, &mut v);
        info_pairs.push((b"length".to_vec(), v));
    } else {
        let mut file_items: Vec<Vec<u8>> = Vec::new();
        for (comps, _, len) in &files {
            let mut path_items: Vec<Vec<u8>> = Vec::new();
            for c in comps {
                path_items.push(bstr(c));
            }
            let mut path_enc = Vec::new();
            enc_list(&path_items, &mut path_enc);
            let mut d = vec![
                (b"length".to_vec(), bint(*len as i64)),
                (b"path".to_vec(), path_enc),
            ];
            let mut enc = Vec::new();
            enc_dict(&mut d, &mut enc);
            file_items.push(enc);
        }
        let mut fl = Vec::new();
        enc_list(&file_items, &mut fl);
        info_pairs.push((b"files".to_vec(), fl));
    }
    info_pairs.push((b"name".to_vec(), bstr(&name)));
    info_pairs.push((b"piece length".to_vec(), bint(piece_len as i64)));
    let mut pieces_enc = Vec::new();
    enc_bytes(&pieces, &mut pieces_enc);
    info_pairs.push((b"pieces".to_vec(), pieces_enc));
    let mut info_enc = Vec::new();
    enc_dict(&mut info_pairs, &mut info_enc);
    let announce = opts
        .trackers
        .first()
        .cloned()
        .unwrap_or_else(|| "udp://tracker.opentrackr.org:1337/announce".to_string());
    let mut top: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    top.push((b"announce".to_vec(), bstr(&announce)));
    if opts.trackers.len() > 1 {
        let mut tiers: Vec<Vec<u8>> = Vec::new();
        for t in &opts.trackers {
            tiers.push({
                let mut inner = Vec::new();
                enc_list(&[bstr(t)], &mut inner);
                inner
            });
        }
        let mut al = Vec::new();
        enc_list(&tiers, &mut al);
        top.push((b"announce-list".to_vec(), al));
    }
    let now = chrono::Utc::now().timestamp();
    top.push((b"creation date".to_vec(), bint(now)));
    top.push((b"created by".to_vec(), bstr("xget")));
    top.push((b"info".to_vec(), info_enc));
    let mut out = Vec::new();
    enc_dict(&mut top, &mut out);
    Ok((out, name, total))
}

pub fn torrent_output_path(source: &Path) -> PathBuf {
    let s = source.to_string_lossy().trim_end_matches('/').to_string();
    PathBuf::from(format!("{s}.torrent"))
}

pub fn create_torrent_file(
    source: &Path,
    trackers: Option<String>,
    name: Option<String>,
    piece: Option<String>,
) -> Result<PathBuf> {
    let tracker_list: Vec<String> = trackers
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let piece_len = match piece {
        Some(p) => Some(parse_piece_size(&p)?),
        None => None,
    };
    let opts = BuildOptions {
        trackers: tracker_list,
        name,
        piece_len,
    };
    let (bytes, torrent_name, total) = build_torrent_bytes(source, &opts)?;
    let meta = crate::torrent::parse_torrent_bytes(&bytes)
        .context("built torrent does not parse (internal error)")?;
    if meta.total_length != total {
        bail!("built torrent length mismatch (internal error)");
    }
    let dest = torrent_output_path(source);
    std::fs::write(&dest, &bytes).with_context(|| format!("cannot write {}", dest.display()))?;
    let pieces = total.div_ceil(meta.piece_length.max(1) as u64);
    println!(
        "xget mktorrent: {} -> {} ({} in {} piece(s), name '{torrent_name}')",
        source.display(),
        dest.display(),
        crate::config::format_bytes(total),
        pieces,
    );
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piece_size_parsing() {
        assert_eq!(parse_piece_size("256K").unwrap(), 256 * 1024);
        assert_eq!(parse_piece_size("1M").unwrap(), 1024 * 1024);
        assert_eq!(parse_piece_size("524288").unwrap(), 524288);
        assert_eq!(parse_piece_size("1m").unwrap(), 1024 * 1024);
        assert!(parse_piece_size("1K").is_err());
        assert!(parse_piece_size("64M").is_err());
        assert!(parse_piece_size("abc").is_err());
    }

    fn tmp_case(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xget-mkt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn single_file_roundtrip() {
        let d = tmp_case("single");
        let f = d.join("hello.bin");
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&f, &data).unwrap();
        let opts = BuildOptions {
            trackers: vec!["udp://t.example:1337/announce".into()],
            name: None,
            piece_len: Some(32 * 1024),
        };
        let (bytes, name, total) = build_torrent_bytes(&f, &opts).unwrap();
        assert_eq!(name, "hello.bin");
        assert_eq!(total, data.len() as u64);
        let meta = crate::torrent::parse_torrent_bytes(&bytes).unwrap();
        assert_eq!(meta.name, "hello.bin");
        assert_eq!(meta.total_length, data.len() as u64);
        assert_eq!(meta.piece_length, 32 * 1024);
        assert_eq!(meta.files.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dir_build_roundtrip() {
        let d = tmp_case("dir");
        let sub = d.join("pack");
        std::fs::create_dir_all(sub.join("inner")).unwrap();
        std::fs::write(sub.join("a.txt"), b"aaa").unwrap();
        std::fs::write(sub.join("inner").join("b.bin"), b"bbbbbb").unwrap();
        let opts = BuildOptions {
            trackers: vec![],
            name: Some("mypack".into()),
            piece_len: Some(16 * 1024),
        };
        let (bytes, name, total) = build_torrent_bytes(&sub, &opts).unwrap();
        assert_eq!(name, "mypack");
        assert_eq!(total, 9);
        let meta = crate::torrent::parse_torrent_bytes(&bytes).unwrap();
        assert_eq!(meta.name, "mypack");
        assert_eq!(meta.total_length, 9);
        assert_eq!(meta.files.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_bad_name_and_empty() {
        let d = tmp_case("bad");
        let f = d.join("x.bin");
        std::fs::write(&f, b"hi").unwrap();
        let opts = BuildOptions {
            trackers: vec![],
            name: Some("a/b".into()),
            piece_len: Some(16 * 1024),
        };
        assert!(build_torrent_bytes(&f, &opts).is_err());
        let empty = d.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(build_torrent_bytes(&empty, &BuildOptions::default()).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
