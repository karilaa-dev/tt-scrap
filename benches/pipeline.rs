//! Deterministic offline workloads. Fixture construction is outside the timed
//! section. Metadata measurements include selection, IDs and cache eviction.
use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};
use tt_scrap::{
    Config,
    model::{Assets, Details, Extraction, Route},
    platform::normalize,
    spool::{CHUNK, Store},
};

fn instagram(kind: &str) -> Value {
    let images = [1080, 750, 640, 480, 320, 240, 150, 1080, 640, 480, 320, 240]
        .into_iter()
        .enumerate()
        .map(|(i, width)| {
            json!({
                "width": width,
                "height": width * 16 / 9,
                "url": format!("https://cdn.example/image-{i}.jpg?expires=1793100000&signature=fixture"),
            })
        })
        .collect::<Vec<_>>();
    let mut data = json!({
        "id":"3902057773219159336_123","media_type":1,
        "image_versions2":{"candidates":images},
        "user":{"username":"creator"},"like_count":92819,"play_count":2753477,
        "comment_count":361,"caption":{"text":"Benchmark fixture"}
    });
    if kind == "video" {
        data["media_type"] = json!(2);
        data["video_duration"] = json!(50.366);
        data["video_versions"] = [720, 720, 640, 640, 480, 480]
            .into_iter()
            .enumerate()
            .map(|(i, width)| {
                json!({
                    "width": width,
                    "height": width * 16 / 9,
                    "bandwidth": 2000000 - i * 100000,
                    "type": 101 + i % 3,
                    "url": format!("https://cdn.example/video-{i}.mp4?expires=1793100000&signature=fixture"),
                    "fallback": format!("https://fallback.example/video-{i}.mp4?expires=1793100000&signature=fixture"),
                })
            })
            .collect();
    } else if kind == "carousel" {
        data["media_type"] = json!(8);
        data["carousel_media_count"] = json!(5);
        data["carousel_media"] = ["photo", "photo", "video", "photo", "photo"]
            .map(instagram)
            .into_iter()
            .collect();
    }
    data
}

fn measure<T>(name: &str, batch: usize, mut work: impl FnMut() -> T) {
    black_box(work());
    if !std::env::args().any(|a| a == "--bench") {
        return;
    }
    for _ in 0..batch * 8 {
        black_box(work());
    }
    let mut ns = [0u64; 5];
    for sample in &mut ns {
        let mut iterations = 0u64;
        let start = Instant::now();
        loop {
            for _ in 0..batch {
                black_box(work());
            }
            iterations += batch as u64;
            let elapsed = start.elapsed();
            if elapsed >= Duration::from_millis(700) {
                *sample = elapsed.as_nanos() as u64 / iterations;
                break;
            }
        }
    }
    ns.sort_unstable();
    println!("{name:<30} {:>10} ns/op median    samples {ns:?}", ns[2]);
}

fn main() {
    let cfg = Config::parse(&HashMap::from([
        ("TT_SCRAP_API_KEY".into(), "fixture-key-only".into()),
        ("DB_URL".into(), "postgresql://localhost/unused".into()),
    ]))
    .unwrap();
    for kind in ["photo", "video", "carousel"] {
        let input = instagram(kind);
        let store = Assets::new(&cfg);
        measure(&format!("instagram/{kind}"), 512, || {
            let batch = store.batch(Route::Instagram("benchmark".into()));
            let post = normalize::instagram(&batch, "DYm5N7px50o", black_box(&input), 0).unwrap();
            assert!(matches!(&post.details, Details::Instagram { media, .. } if !media.is_empty()));
            let url = "https://www.instagram.com/p/DYm5N7px50o/";
            Extraction {
                source_url: url.to_owned(),
                resolved_url: url.to_owned(),
                post: Arc::new(post),
            }
        });
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let store = Store::new(&cfg);
    let input = Bytes::from(vec![17; CHUNK]);
    let size = 4 << 20;
    measure("spool/4-MiB", 4, || {
        runtime.block_on(async {
            let w = store.open(Some(size)).await.unwrap();
            for offset in (0..size).step_by(CHUNK) {
                w.write(offset, input.clone()).await.unwrap();
            }
            assert_eq!(w.seal().unwrap(), size);
            w.verify().unwrap();
            for offset in (0..size).step_by(CHUNK) {
                black_box(w.buffer.chunk(offset, CHUNK).await.unwrap());
            }
        })
    });
    assert_eq!(store.used(), 0);
}
