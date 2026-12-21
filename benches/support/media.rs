use bytes::Bytes;

pub(super) fn mp4_fixture(mdat_bytes: usize) -> Vec<u8> {
    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [
            &((body.len() + 8) as u32).to_be_bytes(),
            kind.as_slice(),
            body,
        ]
        .concat()
    }
    let mut sample = vec![0; 24];
    sample.extend(1080u16.to_be_bytes());
    sample.extend(1920u16.to_be_bytes());
    let description = atom(b"stsd", &[vec![0; 8], atom(b"avc1", &sample)].concat());
    let info = atom(b"minf", &atom(b"stbl", &description));
    let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide");
    let movie = atom(
        b"moov",
        &atom(b"trak", &atom(b"mdia", &[handler, info].concat())),
    );
    [
        atom(b"ftyp", b"isom"),
        atom(b"mdat", &vec![17u8; mdat_bytes]),
        movie,
    ]
    .concat()
}

pub(super) fn jpeg_fixture(width: u16, height: u16) -> Bytes {
    let mut rgb = vec![0u8; usize::from(width) * usize::from(height) * 3];
    for (i, chunk) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        chunk[0] = (i % 251) as u8;
        chunk[1] = ((i / 7) % 251) as u8;
        chunk[2] = ((i / 29) % 251) as u8;
    }
    let mut encoded = Vec::new();
    jpeg_encoder::Encoder::new(&mut encoded, 85)
        .encode(&rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    Bytes::from(encoded)
}
