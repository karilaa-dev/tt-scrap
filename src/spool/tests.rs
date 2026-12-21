use super::*;
use std::time::Duration;

#[tokio::test]
async fn out_of_order_ranges_publish_only_the_contiguous_prefix() {
    for disk in [false, true] {
        let mut cfg = Config::fixture();
        if disk {
            cfg.memory_total = 0;
        }
        let store = Store::new(&cfg);
        let writer = store.open(Some(12)).await.unwrap();
        let b = writer.buffer.clone();
        assert_eq!(b.in_memory(), !disk);
        let (left, right) = tokio::join!(
            writer.write(8, "ijkl".into()),
            writer.write(4, "efgh".into())
        );
        left.unwrap();
        right.unwrap();
        assert!(writer.seal().is_err());
        assert!(futures_util::poll!(std::pin::pin!(b.chunk(0, CHUNK))).is_pending());
        writer.write(0, "ab".into()).await.unwrap();
        assert_eq!(b.chunk(0, CHUNK).await.unwrap(), "ab");
        assert!(writer.write(0, "overlap".into()).await.is_err());
        writer.write(2, "cd".into()).await.unwrap();
        assert_eq!(writer.seal().unwrap(), 12);
        let part = b.chunk(1, 10).await.unwrap();
        assert_eq!(part, "bcdefghijk");
        writer.verify().unwrap();
        let mut reader = b.reader().unwrap();
        reader.seek(SeekFrom::End(-3)).unwrap();
        let mut data = String::new();
        reader.read_to_string(&mut data).unwrap();
        assert_eq!(data, "jkl");
        drop((b, writer, reader));
        assert_eq!(store.used(), if disk { 0 } else { 12 });
        drop(part);
        assert_eq!(store.used(), 0);
    }
}
#[tokio::test]
async fn exact_and_streaming_readers_can_seek_independently_across_segments() {
    const PART: usize = COALESCE_LIMIT + 1;
    const COUNT: usize = 17;
    let input = Bytes::from(
        (0..PART * COUNT)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let store = Store::new(&Config::fixture());
    let writer = store.open(Some(input.len() as u64)).await.unwrap();
    let first = &writer.buffer;
    let second = first.clone();
    assert!(first.try_share());
    // Interleave adjacent spans and gaps, including a write to an occupied gap.
    for i in 0..COUNT {
        let start = (7 * i % COUNT) * PART;
        writer
            .write(start as u64, input.slice(start..start + PART))
            .await
            .unwrap();
        if i == 1 {
            assert!(writer.write((start - 1) as u64, "xx".into()).await.is_err());
        }
    }
    for sealed in [false, true] {
        if sealed {
            assert_eq!(writer.seal().unwrap(), input.len() as u64);
            writer.verify().unwrap();
        }
        for i in 0..COUNT {
            let start = i * PART;
            let at = ((COUNT - i) * PART) - 3;
            let end = (start + PART + 9).min(input.len());
            assert_eq!(
                first.chunk(start as u64, PART + 9).await.unwrap(),
                input[start..end]
            );
            assert_eq!(
                second.next_chunk(at as u64, 12).await.unwrap(),
                input[at..at + 3]
            );
            assert_eq!(
                first.chunk(start as u64, PART).await.unwrap(),
                input[start..start + PART]
            );
            assert_eq!(
                second.take_chunk(at as u64, 1).await.unwrap(),
                input[at..at + 1]
            );
        }
    }
}

#[tokio::test]
async fn sequential_writes_initialize_only_the_received_prefix() {
    let store = Store::new(&Config::fixture());
    let size = 8 << 20;
    let writer = store.open(Some(size)).await.unwrap();
    let stored = || {
        let state = writer.buffer.0.state.lock();
        let Backing::Writable(memory) = &state.backing else {
            panic!("expected RAM");
        };
        assert!(memory.reservation.reserved() >= size);
        memory
            .ready
            .iter()
            .map(|segment| segment.data.len())
            .sum::<usize>()
    };
    assert_eq!(store.used(), size);
    assert_eq!(stored(), 0);
    writer.write(0, Bytes::from_static(b"start")).await.unwrap();
    assert_eq!(stored(), 5);
    writer.write(5, Bytes::from_static(b"more")).await.unwrap();
    assert_eq!(stored(), 9);
    assert_eq!(writer.buffer.chunk(0, CHUNK).await.unwrap(), "startmore");
    drop(writer);
    assert_eq!(store.used(), 0);
}

#[tokio::test]
async fn segment_metadata_does_not_reserve_the_payload_twice_or_force_a_spill() {
    for (parts, spare) in [(32, 8 << 20), (32, 0), (17, 0)] {
        let size = parts * CHUNK as u64;
        let metadata = (parts - INCLUDED_SEGMENTS as u64) * SEGMENT_META_BYTES;
        let mut cfg = Config::fixture();
        cfg.memory_total = size + metadata + spare;
        let store = Store::new(&cfg);
        let writer = store.open(Some(size)).await.unwrap();
        let bytes = Bytes::from(vec![7; CHUNK]);
        for index in 0..parts {
            writer
                .write(index * CHUNK as u64, bytes.clone())
                .await
                .unwrap();
        }
        assert!(writer.buffer.in_memory());
        assert_eq!(store.used(), size + metadata);
        assert_eq!(writer.seal().unwrap(), size);
        writer.verify().unwrap();
        let held = writer.buffer.chunk(0, CHUNK).await.unwrap();
        drop(writer);
        assert_eq!(store.used(), size + metadata);
        drop(held);
        assert_eq!(store.used(), 0);
    }
}

#[tokio::test]
async fn spill_is_anonymous_and_does_not_overcommit() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::fixture();
    cfg.temp_dir = dir.path().display().to_string();
    cfg.memory_file = 16;
    cfg.memory_total = 16;
    let store = Store::new(&cfg);
    let w = store.open(None).await.unwrap();
    w.write(0, "abcdefgh".into()).await.unwrap();
    assert_eq!(store.used(), 16);
    let extra = store.open(Some(1)).await.unwrap();
    assert!(!extra.buffer.in_memory());
    w.write(8, "ijklmnopq".into()).await.unwrap();
    assert_eq!(store.used(), 0);
    assert_eq!(w.seal().unwrap(), 17);
    w.verify().unwrap();
    assert_eq!(w.buffer.chunk(0, CHUNK).await.unwrap(), "abcdefghijklmnopq");
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}
#[tokio::test]
async fn interrupted_writer_releases_all_waiters_even_after_seal() {
    for sealed in [false, true] {
        let w = Store::new(&Config::fixture()).open(Some(2)).await.unwrap();
        let b = w.buffer.clone();
        if sealed {
            w.write(0, "xx".into()).await.unwrap();
            w.seal().unwrap();
        }
        let task = tokio::spawn(async move { b.verified().await });
        tokio::task::yield_now().await;
        drop(w);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
}

#[tokio::test]
async fn shared_upload_can_measure_a_split_movie_before_the_video_finishes() {
    let bytes = crate::media::mp4::video_fixture(250_000, 720, 1280, true);
    let store = Store::new(&Config::fixture());
    let writer = store.open(Some(bytes.len() as u64)).await.unwrap();
    writer.enable_mp4_streaming();
    assert!(writer.buffer.try_share());
    writer
        .write(0, Bytes::copy_from_slice(&bytes[..48]))
        .await
        .unwrap();
    let mut preview = std::pin::pin!(writer.buffer.preview_dimensions());
    assert!(futures_util::poll!(&mut preview).is_pending());
    writer
        .write(48, Bytes::copy_from_slice(&bytes[48..1024]))
        .await
        .unwrap();
    assert_eq!(preview.await, Some((720, 1280)));
    assert!(writer.buffer.try_share());
}

#[tokio::test]
async fn mp4_streaming_reclaims_mdat_and_still_rejects_invalid_mp4() {
    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [
            &((body.len() + 8) as u32).to_be_bytes(),
            kind.as_slice(),
            body,
        ]
        .concat()
    }
    let mut sample = vec![0u8; 24];
    sample.extend(1080u16.to_be_bytes());
    sample.extend(1920u16.to_be_bytes());
    let stsd = atom(b"stsd", &[vec![0u8; 8], atom(b"avc1", &sample)].concat());
    let moov = atom(
        b"moov",
        &atom(
            b"trak",
            &atom(
                b"mdia",
                &[
                    atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide"),
                    atom(b"minf", &atom(b"stbl", &stsd)),
                ]
                .concat(),
            ),
        ),
    );
    let ftyp = atom(b"ftyp", b"isom");
    let mdat = atom(b"mdat", &vec![42u8; 64 << 10]);

    for faststart in [true, false] {
        let bytes = if faststart {
            [ftyp.as_slice(), moov.as_slice(), mdat.as_slice()].concat()
        } else {
            [ftyp.as_slice(), mdat.as_slice(), moov.as_slice()].concat()
        };
        let store = Store::new(&Config::fixture());
        let w = store.open(Some(bytes.len() as u64)).await.unwrap();
        w.enable_mp4_streaming();
        let b = w.buffer.clone();
        let mut uploaded = Vec::with_capacity(bytes.len());
        let mut read_off = 0u64;
        let mut write_off = 0u64;
        let hold = bytes.len().saturating_sub(1024) as u64;

        for chunk in bytes.chunks(8192) {
            w.write(write_off, Bytes::copy_from_slice(chunk))
                .await
                .unwrap();
            write_off += chunk.len() as u64;
            while read_off < write_off.min(hold) {
                let take = b
                    .take_chunk(read_off, (write_off.min(hold) - read_off) as usize)
                    .await
                    .unwrap();
                read_off += take.len() as u64;
                uploaded.extend_from_slice(&take);
            }
        }
        // Before seal(), at least some mdat segments were already cleared in RAM.
        {
            let s = b.0.state.lock();
            let Backing::Writable(m) = &s.backing else {
                panic!("expected Writable");
            };
            assert!(
                m.ready.iter().any(|seg| seg.data.is_empty()),
                "expected in-flight mdat reclamation (faststart={faststart})"
            );
        }
        w.seal().unwrap();
        assert_eq!(
            crate::media::mp4::dimensions(&b).await.unwrap(),
            (1080, 1920)
        );
        w.verify().unwrap();
        while read_off < bytes.len() as u64 {
            let take = b.take_chunk(read_off, 8192).await.unwrap();
            read_off += take.len() as u64;
            uploaded.extend_from_slice(&take);
        }
        assert_eq!(uploaded, bytes);
        // Post-seal take_chunk also cleared the remaining segments.
        {
            let s = b.0.state.lock();
            let Backing::Ready(mem) = &s.backing else {
                panic!("expected Ready");
            };
            assert!(mem.segments.iter().all(|seg| seg.data.is_empty()));
        }
        drop((b, w));
        assert_eq!(store.used(), 0);
    }

    // Corrupt MP4 (missing moov) must still fail validation cleanly.
    let bad = [ftyp.as_slice(), mdat.as_slice()].concat();
    let store = Store::new(&Config::fixture());
    let w = store.open(Some(bad.len() as u64)).await.unwrap();
    w.enable_mp4_streaming();
    w.write(0, Bytes::from(bad)).await.unwrap();
    w.seal().unwrap();
    assert!(crate::media::mp4::dimensions(&w.buffer).await.is_err());
}

#[tokio::test]
async fn tiny_chunks_coalesce_and_excess_segments_spill_cleanly() {
    let store = Store::new(&Config::fixture());
    let w = store.open(None).await.unwrap();
    let mut expected = Vec::new();
    for i in 0..3000u64 {
        let chunk = format!("{i:08}");
        expected.extend_from_slice(chunk.as_bytes());
        w.write(i * 8, Bytes::from(chunk)).await.unwrap();
    }
    // Coalescing collapses 3000 tiny 8-byte chunks into a handful of segments in RAM.
    {
        let s = w.buffer.0.state.lock();
        let Backing::Writable(m) = &s.backing else {
            panic!("expected Writable after coalescing");
        };
        assert!(
            m.ready.len() < 16,
            "expected coalesced segments, got {}",
            m.ready.len()
        );
    }
    assert_eq!(w.seal().unwrap(), expected.len() as u64);
    w.verify().unwrap();
    assert_eq!(
        w.buffer.chunk(0, expected.len()).await.unwrap().as_ref(),
        expected.as_slice()
    );
}

#[tokio::test]
async fn concurrent_range_writers_survive_segment_cap_spill() {
    let mut cfg = Config::fixture();
    // Force a spill once segment metadata grows past the small budget while
    // four range writers are actively writing out-of-order chunks.
    let chunk_size = 16usize;
    let per_worker = 64usize;
    let workers = 4usize;
    let total = (chunk_size * per_worker * workers) as u64;
    cfg.memory_file = total + 64;
    cfg.memory_total = total + 64;
    let store = Store::new(&cfg);
    let w = Arc::new(store.open(Some(total)).await.unwrap());
    let mut expected = vec![0u8; total as usize];
    let mut tasks = Vec::new();
    for worker in 0..workers {
        let w = w.clone();
        let base = worker * per_worker * chunk_size;
        for i in 0..per_worker {
            let off = base + i * chunk_size;
            let fill = ((worker * 67 + i) % 251) as u8;
            expected[off..off + chunk_size].fill(fill);
        }
        tasks.push(tokio::spawn(async move {
            // Write chunks in reverse order so out-of-order pending entries
            // trigger the segment-metadata spill concurrently across workers.
            for i in (0..per_worker).rev() {
                let off = (base + i * chunk_size) as u64;
                let fill = ((worker * 67 + i) % 251) as u8;
                w.write(off, Bytes::from(vec![fill; chunk_size]))
                    .await
                    .unwrap();
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert!(!w.buffer.in_memory(), "expected spill to disk");
    assert_eq!(w.seal().unwrap(), total);
    w.verify().unwrap();
    assert_eq!(
        w.buffer.chunk(0, total as usize).await.unwrap().as_ref(),
        expected.as_slice()
    );
}

#[tokio::test]
async fn shared_buffer_disables_reclaim_for_concurrent_readers_and_rejects_late_share_after_reclaim()
 {
    let data = crate::media::mp4::fixture(64 << 10);
    let total = data.len() as u64;
    let store = Store::new(&Config::fixture());

    // Case 1: sharing before any chunk is reclaimed lets two concurrent
    // take_chunk consumers read every byte cleanly and verify MP4 dimensions.
    let w = store.open(Some(total)).await.unwrap();
    w.enable_mp4_streaming();
    assert!(w.buffer.try_share());
    w.write(0, Bytes::from(data.clone())).await.unwrap();
    w.seal().unwrap();
    assert_eq!(
        crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
        (1280, 720)
    );
    w.verify().unwrap();
    for _ in 0..2 {
        let mut out = Vec::new();
        let mut off = 0u64;
        while off < total {
            let chunk = w.buffer.take_chunk(off, 8192).await.unwrap();
            out.extend_from_slice(&chunk);
            off += chunk.len() as u64;
        }
        assert_eq!(out, data);
    }
    drop(w);
    assert_eq!(store.used(), 0);

    // Case 2: once sole-consumer take_chunk has reclaimed an mdat segment,
    // try_share must refuse late joiners instead of handing them missing bytes.
    let w2 = store.open(Some(total)).await.unwrap();
    w2.enable_mp4_streaming();
    w2.write(0, Bytes::from(data.clone())).await.unwrap();
    let mut off = 0u64;
    while off < total {
        let chunk = w2.buffer.take_chunk(off, 8192).await.unwrap();
        off += chunk.len() as u64;
    }
    assert!(!w2.buffer.try_share());
    drop(w2);
    assert_eq!(store.used(), 0);
}

#[tokio::test]
async fn tight_budget_mp4_streaming_spills_instead_of_failing_after_reclamation() {
    let data = crate::media::mp4::fixture(256 << 10);
    let total = data.len() as u64;
    // Budget fits the payload itself, but NOT worst-case segment metadata.
    let mut cfg = Config::fixture();
    cfg.memory_file = total + 128;
    cfg.memory_total = total + 128;
    let store = Store::new(&cfg);
    let w = store.open(Some(total)).await.unwrap();
    // enable_mp4_streaming must decline destructive reclamation when
    // metadata headroom does not fit in the tight budget.
    w.enable_mp4_streaming();
    // Feed >30 distinct chunks (>COALESCE_LIMIT each so they do not coalesce)
    // while reading concurrently via take_chunk; metadata growth must spill cleanly.
    let step = COALESCE_LIMIT + 1;
    let mut off = 0usize;
    let mut read_off = 0u64;
    let mut collected = Vec::new();
    while off < data.len() {
        let end = (off + step).min(data.len());
        w.write(off as u64, Bytes::copy_from_slice(&data[off..end]))
            .await
            .unwrap();
        off = end;
        while read_off < off as u64 {
            let chunk = w.buffer.take_chunk(read_off, step).await.unwrap();
            collected.extend_from_slice(&chunk);
            read_off += chunk.len() as u64;
        }
    }
    assert!(
        !w.buffer.in_memory(),
        "expected clean disk spill on tight budget"
    );
    assert_eq!(w.seal().unwrap(), total);
    assert_eq!(
        crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
        (1280, 720)
    );
    w.verify().unwrap();
    assert_eq!(collected, data);
    drop(w);
    assert_eq!(store.used(), 0);
}

#[tokio::test]
async fn mp4_reclamation_compacts_non_empty_segments_when_reader_stalls_past_segment_cap() {
    let step = COALESCE_LIMIT + 1;
    // Enough payload for > MAX_MEMORY_SEGMENTS non-coalescing chunks.
    let payload_len = step * (MAX_MEMORY_SEGMENTS + 32);
    let data = crate::media::mp4::fixture(payload_len);
    let total = data.len() as u64;
    let mut cfg = Config::fixture();
    cfg.memory_file = total + MAX_SEGMENT_META + (1 << 20);
    cfg.memory_total = cfg.memory_file;
    let store = Store::new(&cfg);
    let w = store.open(Some(total)).await.unwrap();
    w.enable_mp4_streaming();

    let mut off = 0usize;
    let mut read_off = 0u64;
    let mut collected = Vec::new();
    // Write and consume the first 8 chunks so an early mdat segment is reclaimed.
    for _ in 0..8 {
        let end = (off + step).min(data.len());
        w.write(off as u64, Bytes::copy_from_slice(&data[off..end]))
            .await
            .unwrap();
        off = end;
        while read_off < off as u64 {
            let chunk = w.buffer.take_chunk(read_off, step).await.unwrap();
            collected.extend_from_slice(&chunk);
            read_off += chunk.len() as u64;
        }
    }
    assert!(w.buffer.0.state.lock().cursor.readers.reclaimed());

    // Now stall the reader completely while writing > MAX_MEMORY_SEGMENTS chunks.
    while off < data.len() {
        let end = (off + step).min(data.len());
        w.write(off as u64, Bytes::copy_from_slice(&data[off..end]))
            .await
            .unwrap();
        off = end;
    }
    assert_eq!(w.seal().unwrap(), total);
    assert_eq!(
        crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
        (1280, 720)
    );
    w.verify().unwrap();
    while read_off < total {
        let chunk = w.buffer.take_chunk(read_off, 64 << 10).await.unwrap();
        collected.extend_from_slice(&chunk);
        read_off += chunk.len() as u64;
    }
    assert_eq!(collected, data);
    drop(w);
    assert_eq!(store.used(), 0);
}

#[tokio::test]
async fn mp4_reclamation_handles_many_mdat_boxes_split_into_header_and_payload_chunks() {
    // Construct a valid MP4 with 2,100 mdat boxes (> MAX_MEMORY_SEGMENTS / 2),
    // writing each box as a separate header chunk + payload chunk while streaming
    // through take_chunk, followed by the moov box at the end.
    let base = crate::media::mp4::fixture(64);
    // Extract ftyp (first box) and moov (last box) from the standard fixture.
    let ftyp_len = u32::from_be_bytes(base[0..4].try_into().unwrap()) as usize;
    let ftyp = &base[..ftyp_len];
    let mut pos = ftyp_len;
    let mut moov = Vec::new();
    while pos + 8 <= base.len() {
        let sz = u32::from_be_bytes(base[pos..pos + 4].try_into().unwrap()) as usize;
        if &base[pos + 4..pos + 8] == b"moov" {
            moov.extend_from_slice(&base[pos..pos + sz]);
        }
        pos += sz;
    }
    assert!(!moov.is_empty());

    let mdat_count = MAX_MEMORY_SEGMENTS / 2 + 64;
    let payload_len = COALESCE_LIMIT + 1;
    let box_size = (8 + payload_len) as u32;
    let mut mdat_hdr = [0u8; 8];
    mdat_hdr[..4].copy_from_slice(&box_size.to_be_bytes());
    mdat_hdr[4..8].copy_from_slice(b"mdat");
    let payload = vec![0xABu8; payload_len];

    let total = ftyp.len() as u64 + (mdat_count as u64) * (box_size as u64) + moov.len() as u64;
    let mut cfg = Config::fixture();
    cfg.memory_file = total + MAX_SEGMENT_META + (1 << 20);
    cfg.memory_total = cfg.memory_file;
    let store = Store::new(&cfg);
    let w = store.open(Some(total)).await.unwrap();
    w.enable_mp4_streaming();

    let mut off = 0u64;
    let mut read_off = 0u64;
    w.write(off, Bytes::copy_from_slice(ftyp)).await.unwrap();
    off += ftyp.len() as u64;
    for _ in 0..mdat_count {
        w.write(off, Bytes::copy_from_slice(&mdat_hdr))
            .await
            .unwrap();
        off += 8;
        w.write(off, Bytes::copy_from_slice(&payload))
            .await
            .unwrap();
        off += payload_len as u64;
        while read_off < off {
            let chunk = w.buffer.take_chunk(read_off, 64 << 10).await.unwrap();
            read_off += chunk.len() as u64;
        }
    }
    w.write(off, Bytes::copy_from_slice(&moov)).await.unwrap();
    off += moov.len() as u64;
    assert_eq!(off, total);
    while read_off < total {
        let chunk = w.buffer.take_chunk(read_off, 64 << 10).await.unwrap();
        read_off += chunk.len() as u64;
    }
    assert_eq!(w.seal().unwrap(), total);
    assert_eq!(
        crate::media::mp4::dimensions(&w.buffer).await.unwrap(),
        (1280, 720)
    );
    w.verify().unwrap();
    drop(w);
    assert_eq!(store.used(), 0);
}

#[tokio::test]
async fn only_verification_makes_completion_survive_the_writer() {
    for memory in [0, 1 << 20] {
        let mut cfg = Config::fixture();
        cfg.memory_total = memory;
        let w = Store::new(&cfg).open(Some(4)).await.unwrap();
        let buffer = w.buffer.clone();
        assert!(w.verify().is_err());
        assert!(buffer.reader().is_err());
        assert!(w.seal().is_err());
        w.write(0, "data".into()).await.unwrap();
        assert_eq!(w.seal().unwrap(), 4);
        assert!(w.seal().is_err());
        assert!(w.write(4, "x".into()).await.is_err());
        assert!(buffer.reader().is_ok());
        assert!(futures_util::poll!(std::pin::pin!(buffer.verified())).is_pending());
        w.verify().unwrap();
        w.verify().unwrap();
        drop(w);
        buffer.verified().await.unwrap();
        assert_eq!(buffer.chunk(0, 4).await.unwrap(), "data");
    }
}

#[tokio::test]
async fn reclaimed_bytes_are_unavailable_to_stale_readers() {
    let buffer = Buffer::from_bytes("0123456789");
    let mut reader = buffer.reader().unwrap();
    assert_eq!(buffer.take_chunk(0, 10).await.unwrap(), "0123456789");
    let mut data = [0; 10];
    reader.read_exact(&mut data).unwrap();
    drop(reader);
    assert_eq!(buffer.take_chunk(0, 10).await.unwrap(), "0123456789");
    assert!(!buffer.try_share());
    assert!(buffer.reader().is_err());
    for offset in 0..10 {
        assert!(buffer.chunk(offset, 4).await.is_err());
        assert!(buffer.next_chunk(offset, 4).await.is_err());
        assert!(buffer.take_chunk(offset, 4).await.is_err());
    }
    assert!(buffer.next_chunk(10, 4).await.unwrap().is_empty());
}

#[test]
fn interrupted_disk_ranges_and_spills_fail_before_the_worker_returns() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let mut cfg = Config::fixture();
        cfg.memory_file = 4;
        let store = Store::new(&cfg);
        let w = store.open(None).await.unwrap();
        w.write(0, "data".into()).await.unwrap();
        let disk = store.open(Some(8)).await.unwrap();
        assert!(!disk.buffer.in_memory());
        // Keep the only blocking worker occupied until both futures drop.
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || {
            let _ = hold.recv();
        });
        let mut first = Box::pin(disk.write(0, "abcd".into()));
        assert!(futures_util::poll!(&mut first).is_pending());
        let mut overlap = Box::pin(disk.write(2, "ef".into()));
        assert!(matches!(
            futures_util::poll!(&mut overlap),
            std::task::Poll::Ready(Err(_))
        ));
        let mut other = Box::pin(disk.write(4, "efgh".into()));
        assert!(futures_util::poll!(&mut other).is_pending());
        assert!(disk.seal().is_err());
        drop(first);
        assert!(disk.buffer.failed());
        assert!(disk.buffer.verified().await.is_err());
        assert!(disk.write(0, "late".into()).await.is_err());

        let mut spill = Box::pin(w.write(4, "x".into()));
        assert!(futures_util::poll!(&mut spill).is_pending());
        assert!(matches!(w.buffer.0.state.lock().backing, Backing::Spilling));
        let mut reader = Box::pin(w.buffer.next_chunk(0, 1));
        assert!(futures_util::poll!(&mut reader).is_pending());
        drop(spill);
        assert!(w.buffer.failed());
        assert!(reader.await.is_err());
        assert!(w.buffer.verified().await.is_err());
        assert!(w.seal().is_err());
        drop(release);
        worker.await.unwrap();
        assert!(other.await.is_err());
        tokio::task::spawn_blocking(|| {}).await.unwrap();
        assert_eq!(store.used(), 0);
    });
}
