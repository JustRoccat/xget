use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use quick_xml::Reader;
use quick_xml::XmlVersion;
use quick_xml::events::Event;

use crate::config::{format_bytes, format_duration_precise};
use crate::downloader::{self, DownloadOptions};

#[derive(Debug, Clone)]
pub struct HlsVariant {
    pub bandwidth: u64,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub struct HlsMedia {
    pub segments: Vec<String>,
    pub init: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DashStream {
    pub init: Option<String>,
    pub segments: Vec<String>,
}

pub fn resolve_url(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if rel.is_empty() {
        return base.to_string();
    }
    if let Ok(u) = url::Url::parse(rel)
        && !u.scheme().is_empty()
    {
        return rel.to_string();
    }
    if let Ok(b) = url::Url::parse(base)
        && let Ok(j) = b.join(rel)
    {
        return j.to_string();
    }
    if base.ends_with('/') {
        format!("{base}{rel}")
    } else if let Some(pos) = base.rfind('/') {
        format!("{}/{rel}", &base[..pos])
    } else {
        rel.to_string()
    }
}

fn attr_value(line: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let pos = line.find(&needle)?;
    let mut rest = line[pos + needle.len()..].trim_start();
    if rest.starts_with('"') {
        rest = &rest[1..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    } else {
        let end = rest.find(',').unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

pub fn parse_m3u8_master(text: &str, base: &str) -> Vec<HlsVariant> {
    let lines: Vec<String> = text.lines().map(|l| l.trim().to_string()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].to_uppercase();
        if t.starts_with("#EXT-X-STREAM-INF") {
            let bw = attr_value(&lines[i], "BANDWIDTH")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let mut j = i + 1;
            while j < lines.len() {
                let u = lines[j].trim().to_string();
                if u.is_empty() {
                    j += 1;
                    continue;
                }
                if u.starts_with('#') {
                    break;
                }
                out.push(HlsVariant {
                    bandwidth: bw,
                    uri: resolve_url(base, &u),
                });
                break;
            }
        }
        i += 1;
    }
    out.sort_by_key(|v| v.bandwidth);
    out
}

pub fn parse_m3u8_media(text: &str, base: &str) -> Result<HlsMedia> {
    let mut segments = Vec::new();
    let mut init: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.to_uppercase().starts_with("#EXT-X-KEY") {
            let method = attr_value(t, "METHOD").unwrap_or_default().to_uppercase();
            if method != "NONE" && !method.is_empty() {
                bail!(
                    "encrypted HLS is not supported (EXT-X-KEY METHOD={method}); provide a direct file URL instead"
                );
            }
        }
        if t.to_uppercase().starts_with("#EXT-X-MAP") {
            if let Some(u) = attr_value(t, "URI") {
                let u = u.trim_matches('"').to_string();
                init = Some(resolve_url(base, &u));
            }
            continue;
        }
        if t.starts_with('#') {
            continue;
        }
        segments.push(resolve_url(base, t));
    }
    if segments.is_empty() {
        bail!("playlist has no segments: empty media playlist");
    }
    Ok(HlsMedia { segments, init })
}

fn local_name(name: quick_xml::name::LocalName<'_>) -> String {
    let s = name.as_ref().to_string();
    s.rsplit(':').next_back().unwrap_or(&s).to_string()
}

fn xml_attrs(e: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for a in e.attributes() {
        let Ok(a) = a else { continue };
        let k = a.key.local_name().as_ref().to_string().to_lowercase();
        let v = a
            .normalized_value(XmlVersion::Implicit1_0)
            .map(|c| c.into_owned())
            .unwrap_or_default();
        out.push((k, v));
    }
    out
}

fn attr_get(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn template_expand(tpl: &str, number: u64, bandwidth: u64, rep_id: &str) -> String {
    let mut s = tpl.replace("$RepresentationID$", rep_id);
    s = s.replace("$Bandwidth$", &bandwidth.to_string());
    loop {
        let Some(pos) = s.find("$Number") else {
            break;
        };
        let Some(rel) = s[pos + 1..].find('$') else {
            break;
        };
        let end = pos + 1 + rel;
        let token = s[pos..=end].to_string();
        let replacement = if token == "$Number$" {
            number.to_string()
        } else if token.starts_with("$Number%") && token.ends_with('$') {
            let inner = &token["$Number%".len()..token.len() - 1];
            if let Some(w) = inner.strip_suffix('d').and_then(|x| x.strip_prefix('0'))
                && let Ok(width) = w.parse::<usize>()
            {
                format!("{number:0>width$}")
            } else {
                number.to_string()
            }
        } else {
            break;
        };
        s = s.replacen(&token, &replacement, 1);
    }
    s.replace("$$", "$")
}

#[derive(Debug, Clone, Default)]
struct RepWork {
    bandwidth: u64,
    id: String,
    base: Option<String>,
    tpl_media: Option<String>,
    tpl_init: Option<String>,
    start_number: u64,
    seg_urls: Vec<String>,
    init_url: Option<String>,
    timeline: Vec<u64>,
}

pub fn parse_mpd(text: &str, base: &str) -> Result<DashStream> {
    if text.contains("ContentProtection") {
        bail!(
            "encrypted DASH is not supported (ContentProtection present); provide a direct file URL instead"
        );
    }
    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut reps: Vec<RepWork> = Vec::new();
    let mut cur: Option<RepWork> = None;
    let mut adapt_base: Option<String> = None;
    let mut adapt_media: Option<String> = None;
    let mut adapt_init: Option<String> = None;
    let mut adapt_start: u64 = 1;
    let mut doc_base: Option<String> = None;
    let mut adapt_timeline: Vec<u64> = Vec::new();
    let mut seen_timeline: Vec<u64> = Vec::new();
    let mut base_target: u8 = 0;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = local_name(e.local_name()).to_lowercase();
                let attrs = xml_attrs(e);
                match name.as_str() {
                    "representation" => {
                        if let Some(mut r) = cur.take() {
                            if r.timeline.is_empty() {
                                r.timeline = adapt_timeline.clone();
                            }
                            reps.push(r);
                        }
                        let mut r = RepWork {
                            start_number: adapt_start,
                            ..Default::default()
                        };
                        r.tpl_media = adapt_media.clone();
                        r.tpl_init = adapt_init.clone();
                        r.base = adapt_base.clone();
                        if let Some(v) = attr_get(&attrs, "bandwidth") {
                            r.bandwidth = v.parse::<u64>().unwrap_or(0);
                        }
                        if let Some(v) = attr_get(&attrs, "id") {
                            r.id = v;
                        }
                        cur = Some(r);
                    }
                    "segmenttemplate" => {
                        let media = attr_get(&attrs, "media");
                        let init = attr_get(&attrs, "initialization");
                        let start =
                            attr_get(&attrs, "startnumber").and_then(|v| v.parse::<u64>().ok());
                        match cur.as_mut() {
                            Some(r) => {
                                if media.is_some() {
                                    r.tpl_media = media;
                                }
                                if init.is_some() {
                                    r.tpl_init = init;
                                }
                                if let Some(s) = start {
                                    r.start_number = s;
                                }
                            }
                            None => {
                                if media.is_some() {
                                    adapt_media = media;
                                }
                                if init.is_some() {
                                    adapt_init = init;
                                }
                                if let Some(s) = start {
                                    adapt_start = s;
                                }
                            }
                        }
                    }
                    "initialization" => {
                        if let Some(s) = attr_get(&attrs, "sourceurl")
                            && let Some(r) = cur.as_mut()
                        {
                            r.init_url = Some(s);
                        }
                    }
                    "segmenturl" => {
                        if let Some(s) = attr_get(&attrs, "media")
                            && let Some(r) = cur.as_mut()
                        {
                            r.seg_urls.push(s);
                        }
                    }
                    "s" => {
                        let mut count: u64 = 1;
                        if let Some(v) = attr_get(&attrs, "r") {
                            if let Ok(n) = v.parse::<i64>() {
                                if n >= 0 {
                                    count = (n as u64) + 1;
                                } else {
                                    bail!(
                                        "live DASH with unbounded SegmentTimeline (r=-1) is not supported; provide a direct file URL instead"
                                    );
                                }
                            }
                        }
                        match cur.as_mut() {
                            Some(r) => r.timeline.push(count),
                            None => {
                                adapt_timeline.push(count);
                                seen_timeline.push(count);
                            }
                        }
                    }
                    "baseurl" => {
                        if cur.is_some() {
                            base_target = 1;
                        } else {
                            base_target = 2;
                        }
                    }
                    "contentprotection" => {
                        bail!(
                            "encrypted DASH is not supported (ContentProtection present); provide a direct file URL instead"
                        );
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let name = local_name(e.local_name()).to_lowercase();
                let attrs = xml_attrs(e);
                match name.as_str() {
                    "representation" => {
                        let mut r = RepWork {
                            start_number: adapt_start,
                            ..Default::default()
                        };
                        r.tpl_media = adapt_media.clone();
                        r.tpl_init = adapt_init.clone();
                        r.base = adapt_base.clone();
                        r.timeline = adapt_timeline.clone();
                        if r.timeline.is_empty() {
                            r.timeline = seen_timeline.clone();
                        }
                        if let Some(v) = attr_get(&attrs, "bandwidth") {
                            r.bandwidth = v.parse::<u64>().unwrap_or(0);
                        }
                        if let Some(v) = attr_get(&attrs, "id") {
                            r.id = v;
                        }
                        reps.push(r);
                    }
                    "segmenttemplate" => {
                        let media = attr_get(&attrs, "media");
                        let init = attr_get(&attrs, "initialization");
                        let start =
                            attr_get(&attrs, "startnumber").and_then(|v| v.parse::<u64>().ok());
                        match cur.as_mut() {
                            Some(r) => {
                                if media.is_some() {
                                    r.tpl_media = media;
                                }
                                if init.is_some() {
                                    r.tpl_init = init;
                                }
                                if let Some(s) = start {
                                    r.start_number = s;
                                }
                            }
                            None => {
                                if media.is_some() {
                                    adapt_media = media;
                                }
                                if init.is_some() {
                                    adapt_init = init;
                                }
                                if let Some(s) = start {
                                    adapt_start = s;
                                }
                            }
                        }
                    }
                    "segmenturl" => {
                        if let Some(s) = attr_get(&attrs, "media")
                            && let Some(r) = cur.as_mut()
                        {
                            r.seg_urls.push(s);
                        }
                    }
                    "initialization" => {
                        if let Some(s) = attr_get(&attrs, "sourceurl")
                            && let Some(r) = cur.as_mut()
                        {
                            r.init_url = Some(s);
                        }
                    }
                    "s" => {
                        let mut count: u64 = 1;
                        if let Some(v) = attr_get(&attrs, "r") {
                            if let Ok(n) = v.parse::<i64>() {
                                if n >= 0 {
                                    count = (n as u64) + 1;
                                } else {
                                    bail!(
                                        "live DASH with unbounded SegmentTimeline (r=-1) is not supported; provide a direct file URL instead"
                                    );
                                }
                            }
                        }
                        match cur.as_mut() {
                            Some(r) => r.timeline.push(count),
                            None => {
                                adapt_timeline.push(count);
                                seen_timeline.push(count);
                            }
                        }
                    }
                    "contentprotection" => {
                        bail!(
                            "encrypted DASH is not supported (ContentProtection present); provide a direct file URL instead"
                        );
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) => {
                if base_target != 0 {
                    let txt = e.xml_content(XmlVersion::Implicit1_0).trim().to_string();
                    if !txt.is_empty() {
                        match base_target {
                            1 => {
                                if let Some(r) = cur.as_mut() {
                                    r.base = Some(txt);
                                }
                            }
                            2 => {
                                if doc_base.is_none() {
                                    doc_base = Some(txt.clone());
                                }
                                adapt_base = Some(txt);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = local_name(e.local_name()).to_lowercase();
                match name.as_str() {
                    "representation" => {
                        if let Some(mut r) = cur.take() {
                            if r.timeline.is_empty() {
                                r.timeline = adapt_timeline.clone();
                            }
                            reps.push(r);
                        }
                    }
                    "adaptationset" => {
                        adapt_base = None;
                        adapt_media = None;
                        adapt_init = None;
                        adapt_start = 1;
                        adapt_timeline.clear();
                    }
                    "baseurl" => {
                        base_target = 0;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("invalid MPD XML: {e}"),
            _ => {}
        }
        buf.clear();
    }
    if let Some(mut r) = cur.take() {
        if r.timeline.is_empty() {
            r.timeline = adapt_timeline.clone();
        }
        if r.timeline.is_empty() {
            r.timeline = seen_timeline.clone();
        }
        reps.push(r);
    }
    for r in reps.iter_mut() {
        if r.timeline.is_empty() {
            r.timeline = seen_timeline.clone();
        }
        if r.timeline.is_empty() {
            r.timeline = adapt_timeline.clone();
        }
    }
    if reps.is_empty() {
        bail!("MPD has no Representations; provide a direct file URL instead");
    }
    reps.sort_by_key(|r| r.bandwidth);
    let best = reps.last().cloned().unwrap();
    let ctx_base = best
        .base
        .clone()
        .map(|b| resolve_url(base, &b))
        .or_else(|| doc_base.clone().map(|b| resolve_url(base, &b)))
        .unwrap_or_else(|| base.to_string());
    let init = best
        .init_url
        .clone()
        .or_else(|| {
            best.tpl_init
                .clone()
                .map(|t| template_expand(&t, best.start_number, best.bandwidth, &best.id))
        })
        .map(|u| resolve_url(&ctx_base, &u));
    let mut segments: Vec<String> = Vec::new();
    if !best.seg_urls.is_empty() {
        for u in &best.seg_urls {
            segments.push(resolve_url(&ctx_base, u));
        }
    } else if let Some(tpl) = best.tpl_media.clone() {
        let total: u64 = if best.timeline.is_empty() {
            1
        } else {
            best.timeline.iter().sum()
        };
        if total == 0 || total > 100000 {
            bail!(
                "unsupported DASH SegmentTimeline length ({total}); provide a direct file URL instead"
            );
        }
        for i in 0..total {
            let n = best.start_number + i;
            let u = template_expand(&tpl, n, best.bandwidth, &best.id);
            segments.push(resolve_url(&ctx_base, &u));
        }
    } else if let Some(b) = best.base.clone() {
        segments.push(resolve_url(base, &b));
    } else {
        bail!(
            "unsupported DASH layout (need SegmentTemplate or SegmentList); provide a direct file URL instead"
        );
    }
    if segments.is_empty() {
        bail!("MPD has no segments in the best Representation");
    }
    Ok(DashStream { init, segments })
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .with_context(|| format!("cannot fetch playlist: {url}"))?;
    if !resp.status().is_success() {
        bail!("cannot fetch playlist (HTTP {}): {url}", resp.status());
    }
    resp.text().await.context("cannot read playlist body")
}

fn default_output_name(playlist_url: &str, is_mpd: bool) -> String {
    let mut name = crate::util::filename_from_url(playlist_url);
    if let Some(pos) = name.rfind('.') {
        name.truncate(pos);
    }
    if name.is_empty() {
        name = "stream".to_string();
    }
    if is_mpd {
        format!("{name}.mp4")
    } else {
        format!("{name}.ts")
    }
}

pub fn output_for_hls(
    playlist_url: &str,
    is_mpd: bool,
    output_opt: Option<PathBuf>,
    download_dir: &Path,
) -> PathBuf {
    match output_opt {
        Some(p) => {
            if p.as_os_str().is_empty() {
                return download_dir.join(default_output_name(playlist_url, is_mpd));
            }
            if p.is_dir() {
                return p.join(default_output_name(playlist_url, is_mpd));
            }
            p
        }
        None => download_dir.join(default_output_name(playlist_url, is_mpd)),
    }
}

pub async fn run_hls(
    playlist_url: &str,
    output_opt: Option<PathBuf>,
    download_dir: &Path,
    opts: &DownloadOptions,
) -> Result<(PathBuf, downloader::Summary)> {
    let started = Instant::now();
    let client = crate::engine::http_client(opts.proxy.as_deref())?;
    let body = fetch_text(&client, playlist_url).await?;
    let is_mpd = playlist_url.to_lowercase().contains(".mpd") || body.contains("<MPD");
    let out = output_for_hls(playlist_url, is_mpd, output_opt, download_dir);
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    let (init_url, seg_urls): (Option<String>, Vec<String>) = if is_mpd {
        let s = parse_mpd(&body, playlist_url)?;
        (s.init, s.segments)
    } else {
        let masters = parse_m3u8_master(&body, playlist_url);
        if masters.is_empty() {
            let m = parse_m3u8_media(&body, playlist_url)?;
            (m.init, m.segments)
        } else {
            let best = masters.last().cloned().unwrap();
            println!(
                "xget hls: variant bandwidth {} -> {}",
                best.bandwidth, best.uri
            );
            let media_body = fetch_text(&client, &best.uri).await?;
            let m = parse_m3u8_media(&media_body, &best.uri)?;
            (m.init, m.segments)
        }
    };
    if seg_urls.is_empty() {
        bail!("playlist has no segments");
    }
    println!(
        "xget hls: {} segment(s){} -> {}",
        seg_urls.len(),
        if init_url.is_some() { " + init" } else { "" },
        out.display()
    );
    let tmp_dir = {
        let mut s = out.as_os_str().to_owned();
        s.push(".parts");
        PathBuf::from(s)
    };
    tokio::fs::create_dir_all(&tmp_dir)
        .await
        .with_context(|| format!("cannot create directory {}", tmp_dir.display()))?;
    let seg_opts = DownloadOptions {
        connections: opts.connections,
        speed_limit_bps: opts.speed_limit_bps,
        retries: opts.retries,
        mirrors: Vec::new(),
        allow_h3: false,
        auto_mirror: false,
        proxy: opts.proxy.clone(),
    };
    let mut ordered: Vec<String> = Vec::new();
    if let Some(u) = init_url {
        ordered.push(u);
    }
    ordered.extend(seg_urls.clone());
    let parallel = opts.connections.clamp(1, 32);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(parallel));
    let pb = indicatif::ProgressBar::new(ordered.len() as u64);
    pb.set_style(
        indicatif::ProgressStyle::with_template("{msg} [{bar:32}] {pos}/{len}")
            .unwrap()
            .progress_chars("=>-"),
    );
    pb.set_message("hls");
    let mut set = tokio::task::JoinSet::new();
    for (i, u) in ordered.iter().enumerate() {
        let sem = sem.clone();
        let u = u.clone();
        let tmp = tmp_dir.join(format!("seg{i:06}"));
        let seg_opts = seg_opts.clone();
        let pb = pb.clone();
        set.spawn(async move {
            let _permit = sem
                .acquire_owned()
                .await
                .map_err(|e| anyhow::anyhow!("semaphore closed: {e}"))?;
            let _ = std::fs::remove_file(&tmp);
            downloader::run_download(&u, &tmp, &seg_opts)
                .await
                .with_context(|| format!("segment failed: {u}"))?;
            pb.inc(1);
            Ok::<_, anyhow::Error>(())
        });
    }
    while let Some(r) = set.join_next().await {
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                set.abort_all();
                pb.finish_and_clear();
                return Err(e);
            }
            Err(e) => {
                set.abort_all();
                pb.finish_and_clear();
                return Err(anyhow::anyhow!("segment task failed: {e}"));
            }
        }
    }
    pb.finish_and_clear();
    let mut total_written: u64 = 0;
    let f =
        std::fs::File::create(&out).with_context(|| format!("cannot create {}", out.display()))?;
    let mut writer = std::io::BufWriter::new(f);
    for (i, u) in ordered.iter().enumerate() {
        let tmp = tmp_dir.join(format!("seg{i:06}"));
        let mut f = std::fs::File::open(&tmp)
            .with_context(|| format!("cannot read segment file {}", tmp.display()))?;
        let n = std::io::copy(&mut f, &mut writer)
            .with_context(|| format!("cannot append segment {u}"))?;
        total_written += n;
        let _ = std::fs::remove_file(&tmp);
    }
    use std::io::Write;
    writer.flush()?;
    drop(writer);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let secs = started.elapsed().as_secs_f64().max(0.001);
    println!(
        "xget hls: done {} in {}",
        format_bytes(total_written),
        format_duration_precise(secs)
    );
    Ok((
        out,
        downloader::Summary {
            total_bytes: total_written,
            elapsed_secs: secs,
            avg_bps: total_written as f64 / secs,
            mirrors: Vec::new(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_picks_best_bandwidth() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720\nhi.m3u8\n";
        let v = parse_m3u8_master(text, "https://h/play.m3u8");
        assert_eq!(v.len(), 2);
        assert_eq!(v.last().unwrap().uri, "https://h/hi.m3u8");
        assert_eq!(v.last().unwrap().bandwidth, 2400000);
    }

    #[test]
    fn media_collects_segments_and_init() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=NONE\nseg0.ts\nseg1.ts\nhttps://cdn.h/s2.ts\n";
        let m = parse_m3u8_media(text, "https://h/a/play.m3u8").unwrap();
        assert_eq!(m.init.as_deref(), Some("https://h/a/init.mp4"));
        assert_eq!(m.segments.len(), 3);
        assert_eq!(m.segments[0], "https://h/a/seg0.ts");
        assert_eq!(m.segments[2], "https://cdn.h/s2.ts");
    }

    #[test]
    fn media_rejects_encrypted() {
        let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.key\"\nseg0.ts\n";
        assert!(parse_m3u8_media(text, "https://h/p.m3u8").is_err());
    }

    #[test]
    fn mpd_template_picks_best_and_expands() {
        let mpd = r#"<?xml version="1.0"?><MPD><Period><AdaptationSet><SegmentTemplate initialization="init-$Bandwidth$.mp4" media="seg-$Number%03d$.m4s" startNumber="1"/><Representation id="v1" bandwidth="500000"/><Representation id="v2" bandwidth="2000000"/><SegmentTimeline><S d="2"/><S d="2"/><S d="2"/></SegmentTimeline></AdaptationSet></Period></MPD>"#;
        let s = parse_mpd(mpd, "https://h/manifest.mpd").unwrap();
        assert_eq!(s.segments.len(), 3);
        assert!(s.segments[0].ends_with("seg-001.m4s"));
        assert!(s.init.unwrap().contains("2000000"));
    }

    #[test]
    fn mpd_list_and_protection() {
        let mpd = r#"<MPD><Period><AdaptationSet><Representation bandwidth="100"><SegmentList><Initialization sourceURL="init.mp4"/><SegmentURL media="a1.m4s"/><SegmentURL media="a2.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#;
        let s = parse_mpd(mpd, "https://h/x/m.mpd").unwrap();
        assert_eq!(s.segments, vec!["https://h/x/a1.m4s", "https://h/x/a2.m4s"]);
        assert_eq!(s.init.as_deref(), Some("https://h/x/init.mp4"));
        let enc = "<MPD><Period><AdaptationSet><ContentProtection schemeIdUri=\"x\"/><Representation bandwidth=\"1\"/></AdaptationSet></Period></MPD>";
        assert!(parse_mpd(enc, "https://h/m.mpd").is_err());
    }

    #[test]
    fn resolve_relative_urls() {
        assert_eq!(
            resolve_url("https://h/a/play.m3u8", "seg0.ts"),
            "https://h/a/seg0.ts"
        );
        assert_eq!(
            resolve_url("https://h/a/play.m3u8", "/abs.ts"),
            "https://h/abs.ts"
        );
    }
}
