//! Wire compatibility with the existing session and SDK formats. Keep these
//! routines private to the adapter and test them against the original vectors.
use std::io::{Read, Write};

use aes::{
    Aes128,
    cipher::{
        BlockDecryptMut, BlockEncryptMut, KeyInit, KeyIvInit, StreamCipher,
        block_padding::{NoPadding, Pkcs7},
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, GzBuilder, read::ZlibDecoder, write::ZlibEncoder};
use hex_literal::hex;
use md5::Md5;
use rand::RngCore;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use sm3::Sm3;

use crate::{Error, Result, net::METADATA_LIMIT};

const KEY: [u8; 32] = hex!("c02f250f86cc4f198d5706398d292a8b74169aba61affe7cba02e4a3b5198163");
const AES_KEY: [u8; 16] = hex!("b8d72ddec05142948bbf2dc81d63759c");
const IV: [u8; 16] = hex!("d6c3969582f9ac5313d39c180b54a2bc");
const XTEA_KEY: [u8; 16] = hex!("782399bdfacedead3230313030343034");
const SALT: [u8; 64] = hex!(
    "4dd4c2e6b83162090e52b3c7a6733ba41cb2462b829ab58a196b39db57177524f49baf7f08e8d68d26a72e37c1a95a2f1f05a51892aef2949732b62a38aadd58"
);
pub const FLAGS: [u8; 8] = hex!("0004000000000000");

#[inline]
pub fn random<const N: usize>() -> [u8; N] {
    let mut a = [0; N];
    rand::thread_rng().fill_bytes(&mut a);
    a
}

#[inline]
fn hex_encode_16(digest: &[u8]) -> [u8; 32] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 32];
    for (i, &b) in digest[..16].iter().enumerate() {
        out[2 * i] = HEX[(b >> 4) as usize];
        out[2 * i + 1] = HEX[(b & 0x0f) as usize];
    }
    out
}
pub fn invalid() -> Error {
    Error::new(
        "upstream_invalid_response",
        "The upstream service returned an invalid response.",
        502,
    )
}

fn tt_encrypt(payload: &[u8], seed: [u8; 32]) -> Vec<u8> {
    let material = Sha512::new()
        .chain_update(Sha512::digest(seed))
        .chain_update(SALT)
        .finalize();
    let mut raw = Vec::with_capacity(payload.len() + 64);
    raw.extend_from_slice(&Sha512::digest(payload));
    raw.extend_from_slice(payload);
    let encrypted =
        cbc::Encryptor::<Aes128>::new((&material[..16]).into(), (&material[16..32]).into())
            .encrypt_padded_vec_mut::<Pkcs7>(&raw);
    [&hex!("746305100000")[..], &seed, &encrypted].concat()
}

pub fn registration(value: &serde_json::Value) -> Result<Vec<u8>> {
    let mut encoder = GzBuilder::new()
        .operating_system(0)
        .write(Vec::new(), Compression::default());
    serde_json::to_writer(&mut encoder, value).map_err(|_| Error::internal())?;
    Ok(tt_encrypt(
        &encoder.finish().map_err(|_| Error::internal())?,
        random(),
    ))
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}
fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}
fn le64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

fn xtea(input: &mut [u8], mut iv: [u8; 8], decrypt: bool) {
    const DELTA: u32 = 0x9e3779b9;
    let rounds = 32 + (le32(&iv) % 5) * 8;
    let mix = |word: u32, sum: u32, i: u32| {
        let k = be32(&XTEA_KEY[i as usize * 4..]);
        ((word << 4) ^ (word >> 5)).wrapping_add(word) ^ sum.wrapping_add(k)
    };
    for block in input.as_chunks_mut::<8>().0 {
        let previous = *block;
        if !decrypt {
            for (v, c) in block.iter_mut().zip(iv) {
                *v ^= c;
            }
        }
        let (mut a, mut b) = (be32(block), be32(&block[4..]));
        if decrypt {
            let mut sum = DELTA.wrapping_mul(rounds);
            for _ in 0..rounds {
                b = b.wrapping_sub(mix(a, sum, (sum >> 11) & 3));
                sum = sum.wrapping_sub(DELTA);
                a = a.wrapping_sub(mix(b, sum, sum & 3));
            }
        } else {
            let mut sum = 0;
            for _ in 0..rounds {
                a = a.wrapping_add(mix(b, sum, sum & 3));
                sum = sum.wrapping_add(DELTA);
                b = b.wrapping_add(mix(a, sum, (sum >> 11) & 3));
            }
        }
        block[..4].copy_from_slice(&a.to_be_bytes());
        block[4..].copy_from_slice(&b.to_be_bytes());
        if decrypt {
            for (v, c) in block.iter_mut().zip(iv) {
                *v ^= c;
            }
            iv = previous;
        } else {
            iv.copy_from_slice(block);
        }
    }
}

fn sdk_iv(nonce: &[u8]) -> [u8; 8] {
    let mut iv = hex!("0000000027042020");
    iv[..4].copy_from_slice(nonce);
    iv
}

fn random_pad(bytes: &mut Vec<u8>) {
    let size = 16 - bytes.len() % 16;
    bytes.extend_from_slice(&random::<16>()[..size - 1]);
    bytes.push(size as u8);
}

pub fn encode_sdk(payload: &[u8], nonce: [u8; 4]) -> Result<Vec<u8>> {
    if payload.len() > METADATA_LIMIT {
        return Err(invalid());
    }
    let mut header = vec![0, (random::<1>()[0] & 0xfc) | 1];
    header.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    let mut z = ZlibEncoder::new(header, Compression::fast());
    z.write_all(payload).map_err(|_| Error::internal())?;
    let mut bytes = z.finish().map_err(|_| Error::internal())?;
    bytes.resize(1 + (bytes.len() - 1).next_multiple_of(8) + 8, 0);
    xtea(&mut bytes[1..], sdk_iv(&nonce), false);
    bytes[0] = bytes[1] ^ 3;
    bytes.extend_from_slice(&nonce);
    random_pad(&mut bytes);
    let len = bytes.len();
    cbc::Encryptor::<Aes128>::new(&AES_KEY.into(), &IV.into())
        .encrypt_padded_mut::<NoPadding>(&mut bytes, len)
        .map_err(|_| invalid())?;
    Ok(bytes)
}

pub fn decode_sdk(encrypted: &[u8]) -> Result<Vec<u8>> {
    if encrypted.is_empty()
        || encrypted.len() > METADATA_LIMIT
        || !encrypted.len().is_multiple_of(16)
    {
        return Err(invalid());
    }
    let mut raw = cbc::Decryptor::<Aes128>::new(&AES_KEY.into(), &IV.into())
        .decrypt_padded_vec_mut::<NoPadding>(encrypted)
        .map_err(|_| invalid())?;
    let pad = raw[raw.len() - 1] as usize;
    if !(1..=16).contains(&pad) {
        return Err(invalid());
    }
    raw.truncate(raw.len() - pad);
    if raw.len() < 13 || raw.len() % 8 != 5 || raw[0] != (raw[1] ^ 3) {
        return Err(invalid());
    }
    let end = raw.len() - 4;
    let (data, nonce) = raw.split_at_mut(end);
    let inner = &mut data[1..];
    xtea(inner, sdk_iv(nonce), true);
    let off = match inner[0] & 3 {
        0 => 4,
        x => x as usize,
    };
    let size = le32(&inner[off..]) as usize;
    if size > METADATA_LIMIT {
        return Err(invalid());
    }
    let mut output = Vec::with_capacity(size.min(65536));
    ZlibDecoder::new(&inner[off + 4..])
        .take(size as u64 + 1)
        .read_to_end(&mut output)
        .map_err(|_| invalid())?;
    if output.len() != size {
        return Err(invalid());
    }
    Ok(output)
}

fn padded(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len() + 16);
    result.extend_from_slice(bytes);
    let pad = 16 - result.len() % 16;
    result.resize(result.len() + pad, pad as u8);
    result
}

fn simon(data: &mut [u8], key: &[u8]) {
    let mut keys = [0u64; 72];
    for (slot, value) in keys.iter_mut().zip(key.as_chunks::<8>().0) {
        *slot = le64(value);
    }
    for r in 4..72 {
        let x = keys[r - 1].rotate_right(3) ^ keys[r - 3];
        keys[r] = !keys[r - 4]
            ^ x
            ^ x.rotate_right(1)
            ^ ((0x3dc94c3a046d678bu64 >> ((r - 4) % 62)) & 1)
            ^ 3;
    }
    for block in data.as_chunks_mut::<16>().0 {
        let (mut l, mut r) = (le64(block), le64(&block[8..]));
        for &k in &keys {
            (l, r) = (
                r,
                l ^ (r.rotate_left(1) & r.rotate_left(8)) ^ r.rotate_left(2) ^ k,
            );
        }
        block[..8].copy_from_slice(&l.to_le_bytes());
        block[8..].copy_from_slice(&r.to_le_bytes());
    }
}

pub fn argus(
    payload: &[u8],
    seed: [u8; 4],
    prefix: [u8; 9],
    padding: Option<&[u8]>,
) -> Result<String> {
    let h = Sm3::new()
        .chain_update(KEY)
        .chain_update(seed)
        .chain_update(KEY)
        .finalize();
    let pad_len = 16 - (payload.len() % 16);
    let body_len = payload.len() + pad_len;
    let mut out = Vec::with_capacity(2 + 9 + 8 + body_len + 2 + 16);
    out.extend_from_slice(&seed[..2]);
    out.extend_from_slice(&prefix);
    out.extend_from_slice(&FLAGS);
    let body_start = out.len();
    out.extend_from_slice(payload);
    out.resize(body_start + body_len, pad_len as u8);
    simon(&mut out[body_start..], &h);
    let first = u32::from(seed[2]);
    let mask = (!((first >> 5) ^ (u32::from(seed[3]) | (first << 11)) ^ first)).to_le_bytes();
    for (b, m) in out[11..].iter_mut().zip(mask.into_iter().cycle()) {
        *b ^= m;
    }
    out[11..].reverse();
    out.extend_from_slice(&seed[2..]);
    if let Some(pad) = padding {
        out.extend_from_slice(pad);
    } else {
        let size = 16 - (out.len() - 2) % 16;
        out.extend_from_slice(&random::<16>()[..size - 1]);
        out.push(size as u8);
    }
    let enc_len = out.len() - 2;
    cbc::Encryptor::<Aes128>::new(&Md5::digest(&KEY[..16]), &Md5::digest(&KEY[16..]))
        .encrypt_padded_mut::<NoPadding>(&mut out[2..], enc_len)
        .map_err(|_| invalid())?;
    Ok(STANDARD.encode(&out))
}

pub fn ladon(timestamp: i64, seed: [u8; 4]) -> String {
    let raw_digest = Md5::new()
        .chain_update(seed)
        .chain_update(b"1233")
        .finalize();
    let digest = hex_encode_16(&raw_digest);
    let chunks = digest.as_chunks::<8>().0;
    let mut key = u64::from_le_bytes(chunks[0]);
    let mut a = u64::from_le_bytes(chunks[1]);
    let mut b = u64::from_le_bytes(chunks[2]);
    let mut c = u64::from_le_bytes(chunks[3]);
    let mut keys = [0u64; 34];
    keys[0] = key;
    for (i, slot) in keys[1..].iter_mut().enumerate() {
        let n = a.rotate_right(8).wrapping_add(key) ^ i as u64;
        key = n ^ key.rotate_left(3);
        (a, b, c) = (b, c, n);
        *slot = key;
    }
    let mut buf = [0u8; 68];
    buf[..4].copy_from_slice(&seed);
    let mut cursor = std::io::Cursor::new(&mut buf[4..]);
    let _ = write!(cursor, "{timestamp}-2142840551-1233");
    let plain_len = cursor.position() as usize;
    let pad = 16 - (plain_len % 16);
    let body_len = plain_len + pad;
    buf[4 + plain_len..4 + body_len].fill(pad as u8);
    for block in buf[4..4 + body_len].as_chunks_mut::<16>().0 {
        let (mut l, mut r) = (le64(block), le64(&block[8..]));
        for &k in &keys {
            r = k ^ l.wrapping_add(r.rotate_right(8));
            l = r ^ l.rotate_left(3);
        }
        block[..8].copy_from_slice(&l.to_le_bytes());
        block[8..].copy_from_slice(&r.to_le_bytes());
    }
    STANDARD.encode(&buf[..4 + body_len])
}

pub fn proof(version: u8, nonce: u32, query: &str, body: &[u8; 16]) -> Result<[u8; 12]> {
    let marker = [0, 0, 0, 1];
    let key = || hex_encode_16(&Md5::digest(nonce.to_be_bytes()));
    let flip = |data: &[u8]| u32::from_le_bytes(std::array::from_fn(|i| data[i].rotate_left(4)));
    let words = match version {
        1..=6 => [&marker[..], body, query.as_bytes()].map(|data| match version {
            1 => le32(&Md5::digest(data)),
            2 => flip(&Md5::digest(data)),
            3 => le32(&Md5::digest(data)) ^ 0x5a5a5a5a,
            4 => be32(&Md5::digest(data)).reverse_bits(),
            5 => le32(&Sm3::digest(data)[28..]),
            _ => {
                let mut bytes = padded(data);
                let k = key();
                let (key, iv) = k.split_at(16);
                ofb::Ofb::<Aes128>::new(key.into(), iv.into()).apply_keystream(&mut bytes);
                le32(&bytes[bytes.len() - 4..])
            }
        }),
        7 => {
            let mut enc = marker;
            rc4::Rc4::<rc4::consts::U32>::new((&key()).into()).apply_keystream(&mut enc);
            [
                be32(&enc).reverse_bits(),
                le32(&Md5::digest(body)[12..]),
                le32(&Sha256::digest(query)) ^ 0x5a5a5a5a,
            ]
        }
        8 => [
            flip(&Sha256::digest(marker)),
            crc32fast::hash(body).reverse_bits(),
            le32(&Sha1::digest(query)) ^ 0x5a5a5a5a,
        ],
        _ => return Err(invalid()),
    };
    let mut result = [0; 12];
    for (slot, word) in result.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&(word ^ nonce).to_be_bytes());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    fn bytes(v: &Value) -> Vec<u8> {
        hex::decode(v.as_str().unwrap()).unwrap()
    }
    fn fixed<const N: usize>(v: &Value) -> [u8; N] {
        bytes(v).try_into().unwrap()
    }

    #[test]
    fn original_vectors() {
        let v: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/node-crypto-goldens.json"
        ))
        .unwrap();
        for t in v["dynamic"].as_array().unwrap() {
            let out = proof(
                t["version"].as_u64().unwrap() as u8,
                t["nonce"].as_u64().unwrap() as u32,
                t["query"].as_str().unwrap(),
                &fixed(&t["body"]),
            )
            .unwrap();
            assert_eq!(hex::encode(out), t["expected"]);
        }
        let a = &v["argus"];
        assert_eq!(
            argus(
                &bytes(&a["payload"]),
                fixed(&a["seed"]),
                fixed(&a["prefix"]),
                Some(&bytes(&a["padding"]))
            )
            .unwrap(),
            a["expected"]
        );
        let l = &v["ladon"];
        assert_eq!(
            ladon(l["timestamp"].as_i64().unwrap(), fixed(&l["seed"])),
            l["expected"]
        );
        let t = &v["ttencrypt"];
        assert_eq!(
            hex::encode(tt_encrypt(&bytes(&t["payload"]), fixed(&t["seed"]))),
            t["expected"]
        );
        for x in v["xtea"].as_array().unwrap() {
            let mut b = bytes(&x["payload"]);
            xtea(&mut b, fixed(&x["iv"]), false);
            assert_eq!(hex::encode(&b), x["expected"]);
            xtea(&mut b, fixed(&x["iv"]), true);
            assert_eq!(hex::encode(b), x["payload"]);
        }
        for sdk in v["sdk"].as_array().unwrap() {
            assert_eq!(
                hex::encode(decode_sdk(&bytes(&sdk["expected"])).unwrap()),
                sdk["payload"]
            );
        }
    }

    #[test]
    fn sdk_round_trip_and_bounds() {
        for n in 0u32..5 {
            let input = "zero\0 UTF-8 café".as_bytes();
            assert_eq!(
                decode_sdk(&encode_sdk(input, n.to_le_bytes()).unwrap()).unwrap(),
                input
            );
        }
        for raw in [vec![], vec![0], vec![0; 16], vec![0; METADATA_LIMIT + 16]] {
            assert!(decode_sdk(&raw).is_err());
        }
    }
}
