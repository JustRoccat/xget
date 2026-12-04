use criterion::{Criterion, black_box, criterion_group, criterion_main};
use std::sync::atomic::{AtomicU64, Ordering};

fn bench_filename_from_url(c: &mut Criterion) {
    let urls = [
        "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.9.tar.xz",
        "https://example.com/download.bin?file=report.pdf&x=1",
        "https://example.com/files/%E2%82%ACrates.bin",
    ];
    c.bench_function("filename_from_url", |b| {
        b.iter(|| {
            for u in urls {
                black_box(xget::util::filename_from_url(black_box(u)));
            }
        })
    });
}

fn bench_parse_speed_limit(c: &mut Criterion) {
    let inputs = ["500K", "2M", "1.5G", "0", "unlimited"];
    c.bench_function("parse_speed_limit", |b| {
        b.iter(|| {
            for s in inputs {
                let _ = black_box(xget::config::parse_speed_limit(black_box(s)));
            }
        })
    });
}

static BENCH_N: AtomicU64 = AtomicU64::new(0);

fn bench_split_manifest_roundtrip(c: &mut Criterion) {
    c.bench_function("split manifest roundtrip", |b| {
        b.iter(|| {
            let n = BENCH_N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("xget-bench-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let src = dir.join("data.bin");
            let data: Vec<u8> = (0..262_144u32).map(|i| (i % 251) as u8).collect();
            std::fs::write(&src, &data).unwrap();
            let (manifest, _) = xget::split::split_file(
                &src,
                &xget::split::SplitOptions {
                    size: Some(64 * 1024),
                    ..Default::default()
                },
            )
            .unwrap();
            let dest = dir.join("back.bin");
            let bytes = xget::split::join_parts(&manifest, &dest).unwrap();
            black_box(bytes);
            let _ = std::fs::remove_dir_all(&dir);
        })
    });
}

criterion_group!(
    benches,
    bench_filename_from_url,
    bench_parse_speed_limit,
    bench_split_manifest_roundtrip
);
criterion_main!(benches);
