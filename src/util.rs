use std::path::Path;

pub fn sanitize_filename(name: &str) -> String {
    let n: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let n = n.trim();
    if n.is_empty() || n == "." || n == ".." {
        "download.bin".to_string()
    } else {
        n.to_string()
    }
}

pub fn percent_decode(s: &str) -> String {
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

pub fn filename_from_url(url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url) {
        if let Some(q) = parsed.query() {
            for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
                if (k == "file" || k == "name" || k == "filename") && !v.is_empty() {
                    return sanitize_filename(&v);
                }
            }
        }
        if let Some(seg) = parsed
            .path_segments()
            .and_then(|mut s| s.rfind(|p| !p.is_empty()))
        {
            let decoded = percent_decode(seg);
            if !decoded.is_empty() {
                return sanitize_filename(&decoded);
            }
        }
    }
    let tail = url.split(['?', '#']).next().unwrap_or(url);
    let tail = tail.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if tail.is_empty() {
        "download.bin".to_string()
    } else {
        sanitize_filename(tail)
    }
}

pub fn short_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_edge_cases() {
        assert_eq!(sanitize_filename(""), "download.bin");
        assert_eq!(sanitize_filename("."), "download.bin");
        assert_eq!(sanitize_filename(".."), "download.bin");
        assert_eq!(sanitize_filename("  "), "download.bin");
        assert_eq!(sanitize_filename("a/b\\c"), "a_b_c");
        assert_eq!(sanitize_filename("ok.bin"), "ok.bin");
    }

    #[test]
    fn decode_roundtrip() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%2F"), "/");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn filename_from_shapes() {
        assert_eq!(filename_from_url("https://h/dir/f.bin"), "f.bin");
        assert_eq!(filename_from_url("https://h/dir/"), "dir");
        assert_eq!(filename_from_url("https://h/d?file=my.bin"), "my.bin");
        assert_eq!(filename_from_url("https://h/%41.bin"), "A.bin");
        assert_eq!(filename_from_url(""), "download.bin");
    }
}
