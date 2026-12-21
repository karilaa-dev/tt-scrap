use super::*;
use crate::spool::CHUNK;
use futures_util::future::try_join_all;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn strong_etag(res: &MediaResponse) -> Option<&str> {
    let v = net::header(res.response.headers(), "etag");
    let opaque = v.strip_prefix('"')?.strip_suffix('"')?;
    opaque
        .bytes()
        .all(|b| b == b'!' || (0x23..=0x7e).contains(&b))
        .then_some(v)
}

pub(super) fn invalid_range() -> Error {
    invalid("Media download returned an invalid range")
}

fn parse(raw: &str) -> Option<(u64, u64, u64)> {
    let v = raw.strip_prefix("bytes ")?;
    let (span, total) = v.split_once('/')?;
    let (from, to) = span.split_once('-')?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let (from, to, total) = (number(from)?, number(to)?, number(total)?);
    (from <= to && to < total && total <= i64::MAX as u64).then(|| (from, to + 1, total))
}
pub(super) fn bounds(res: &MediaResponse) -> Result<(u64, u64, u64)> {
    let (from, end, total) =
        parse(net::header(res.response.headers(), "content-range")).ok_or_else(invalid_range)?;
    if res.length.is_some_and(|n| n != end - from) {
        return Err(invalid_range());
    }
    Ok((from, end, total))
}

pub(super) enum Plan {
    Whole(Option<u64>),
    Parallel { end: u64, total: u64, tag: String },
}

impl Plan {
    pub(super) fn lengths(&self) -> (Option<u64>, Option<u64>) {
        match self {
            Self::Whole(length) => (*length, *length),
            Self::Parallel { end, total, .. } => (Some(*end), Some(*total)),
        }
    }
}

impl Transfer<'_> {
    pub(super) async fn begin(&self, source: &str, ranged: bool) -> Result<(MediaResponse, Plan)> {
        let maximum = self.limits.maximum;
        let mut response = self
            .open(source, ranged.then_some((0, FIRST_PART)), None)
            .await?;
        if ranged && response.response.status() == 206 {
            let (from, end, total) = bounds(&response)?;
            if from != 0 {
                return Err(invalid_range());
            }
            if maximum > 0 && total > maximum {
                return Err(too_large());
            }
            if end == total {
                return Ok((response, Plan::Whole(Some(total))));
            }
            if let Some(tag) = strong_etag(&response).map(str::to_owned) {
                return Ok((response, Plan::Parallel { end, total, tag }));
            }
            // The partial representation is unsafe to combine. Release its
            // connection before the single full-body fallback.
            self.batch
                .dl
                .record_weak_etag(source, response.response.url());
            drop(response);
            response = self.open(source, None, None).await?;
        }
        if response.response.status() != 200 {
            return Err(invalid("Media download returned an unsuccessful response"));
        }
        if maximum > 0 && response.length.is_some_and(|n| n > maximum) {
            return Err(too_large());
        }
        let plan = Plan::Whole(response.length);
        Ok((response, plan))
    }
}

struct Ranges<'a> {
    transfer: &'a Transfer<'a>,
    writer: &'a Writer,
    source: &'a str,
    final_url: Url,
    tag: String,
    next: AtomicU64,
    part: u64,
    total: u64,
}

impl Transfer<'_> {
    pub(super) async fn ranges(
        &self,
        writer: &Writer,
        response: MediaResponse,
        source: &str,
        tag: String,
        end: u64,
        total: u64,
    ) -> Result<Option<Sha256>> {
        let dl = self.batch.dl;
        let slots = dl.service.cfg.parts;
        let part = FIRST_PART.max((total - end).div_ceil(2 * slots as u64));
        let job = Ranges {
            transfer: self,
            writer,
            source,
            final_url: response.response.url().clone(),
            tag,
            next: AtomicU64::new(end),
            part,
            total,
        };
        let helpers = (0..(slots - 1).min((total - end).div_ceil(part) as usize))
            .map_while(|_| dl.gate.try_acquire())
            .map(|permit| {
                let work = job.work();
                async move {
                    let _permit = permit;
                    work.await
                }
            });
        let first = async {
            let mut offset = 0;
            self.limits
                .copy(writer, response, &mut offset, Some(end), None)
                .await?;
            // The original connection is also available after the prefix.
            job.work().await
        };
        let digest = async {
            if !self.checksum {
                return Ok(None);
            }
            let mut hash = Sha256::new();
            let mut offset = 0;
            while offset < total {
                let bytes = writer.buffer.next_chunk(offset, CHUNK).await?;
                if bytes.is_empty() {
                    return Err(truncated());
                }
                offset += bytes.len() as u64;
                hash.update(&bytes);
            }
            Ok(Some(hash))
        };
        let (_, _, hash) = tokio::try_join!(first, try_join_all(helpers), digest)?;
        Ok(hash)
    }
}
impl Ranges<'_> {
    async fn work(&self) -> Result<()> {
        loop {
            let start = self.next.fetch_add(self.part, Ordering::Relaxed);
            if start >= self.total {
                return Ok(());
            }
            self.fetch(start, self.total.min(start + self.part)).await?;
        }
    }
    async fn fetch(&self, mut offset: u64, end: u64) -> Result<()> {
        let t = self.transfer;
        let mut last = invalid_range();
        for i in 0..t.batch.dl.service.cfg.download_attempts {
            if i > 0 {
                if !t.op.check_may_retry(&last) {
                    break;
                }
                sleep(t.delay(i - 1)).await;
                if !t.op.retry_with_error("media_range", Some(&last)) {
                    break;
                }
            }
            let source = if i % 2 == 0 {
                self.final_url.as_str()
            } else {
                self.source
            };
            let response = match t.open(source, Some((offset, end)), Some(&self.tag)).await {
                Ok(v) => v,
                Err(e) if failure::recoverable(&e) => return Err(e),
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            let status = response.response.status().as_u16();
            if response.response.url() != &self.final_url {
                last = invalid_range();
                continue;
            }
            if status == 200 || status == 206 && strong_etag(&response) != Some(self.tag.as_str()) {
                // Never combine different representations, even with equal sizes.
                return Err(invalid("Media changed during download"));
            }
            if status != 206 || bounds(&response).ok() != Some((offset, end, self.total)) {
                last = invalid_range();
                continue;
            }
            match t
                .limits
                .copy(self.writer, response, &mut offset, Some(end), None)
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) if offset >= end => return Err(e),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_only_bounded_byte_ranges() {
        assert_eq!(parse("bytes 0-0/1"), Some((0, 1, 1)));
        for s in [
            "bytes 4-4/4",
            "bytes 2-1/3",
            "bytes 0-1/*",
            "bytes -1-1/2",
            "items 0-0/1",
            "bytes 0-18446744073709551615/2147483648",
            "bytes 1-3/4/5",
        ] {
            assert!(parse(s).is_none());
        }
    }
}
