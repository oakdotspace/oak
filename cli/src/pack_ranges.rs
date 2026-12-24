//! Downloading files the server keeps packed together.
//!
//! A chunk download answer can carry [`PackRange`]s: byte ranges of an
//! object that holds many small files end to end. Each is fetched once and
//! cut into its files, whose bytes are what each file's own download would
//! have answered with, so callers decode and check them the same way.

use oak_core::protocol::PackRange;
use oak_core::{OakError, Result};

/// The files of one range: `(file hash, stored bytes)` each.
pub(crate) type RangeFiles = Vec<(String, Vec<u8>)>;

/// Fetch one range and cut it into its files.
pub(crate) async fn fetch(client: &reqwest::Client, range: &PackRange) -> Result<RangeFiles> {
    let response = client
        .get(&range.download_url)
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !response.status().is_success() {
        return Err(OakError::Server(format!(
            "Failed to download a range of packed files ({}): {}",
            response.status(),
            crate::http::error_text(response).await
        )));
    }
    let bytes = crate::http::bytes_capped(response, range.len, "packed files").await?;
    cut(range, &bytes)
}

/// Downloads up to this size in all go over the API's own connection when
/// they come from the same server: opening another one takes two round trips
/// before its first byte. Larger ones are worth several connections.
const API_CONNECTION_BYTES: u64 = 2 * 1024 * 1024;

/// The client to download `ranges` with: the API's when the server `remote`
/// has them itself and they are small, otherwise `download`.
pub(crate) fn client_for(
    ranges: &[PackRange],
    batch_url: Option<&str>,
    remote: &str,
    download: &reqwest::Client,
) -> reqwest::Client {
    if small_and_from(ranges, batch_url, remote) {
        crate::http::api_client()
    } else {
        download.clone()
    }
}

fn small_and_from(ranges: &[PackRange], batch_url: Option<&str>, remote: &str) -> bool {
    let origin = |url: &str| reqwest::Url::parse(url).ok().map(|url| url.origin());
    let Some(server) = origin(remote) else {
        return false;
    };
    ranges.iter().map(|range| range.len).sum::<u64>() <= API_CONNECTION_BYTES
        && ranges
            .iter()
            .map(|range| range.download_url.as_str())
            .chain(batch_url)
            .all(|url| origin(url).as_ref() == Some(&server))
}

/// Ranges no larger than this are worth asking for together.
const BATCH_RANGE_BYTES: u64 = 256 * 1024;
/// What one batch asks for at most (the server takes 64 ranges and 8 MiB).
const BATCH_RANGES: usize = 64;
const BATCH_BYTES: u64 = 4 * 1024 * 1024;

/// Ranges to download with one request each.
pub(crate) fn plan(ranges: Vec<PackRange>, batch_url: Option<&str>) -> Vec<Vec<PackRange>> {
    if batch_url.is_none() {
        return ranges.into_iter().map(|range| vec![range]).collect();
    }
    let mut groups = Vec::new();
    let mut group: Vec<PackRange> = Vec::new();
    let mut bytes = 0;
    for range in ranges {
        if range.len > BATCH_RANGE_BYTES {
            groups.push(vec![range]);
            continue;
        }
        if group.len() == BATCH_RANGES || bytes + range.len > BATCH_BYTES {
            groups.extend((!group.is_empty()).then(|| std::mem::take(&mut group)));
            bytes = 0;
        }
        bytes += range.len;
        group.push(range);
    }
    groups.extend((!group.is_empty()).then_some(group));
    groups
}

/// Fetch a group [`plan`] made. A range a batch leaves out, or every range of
/// a batch that fails, is fetched on its own.
pub(crate) async fn fetch_group(
    client: &reqwest::Client,
    group: Vec<PackRange>,
    batch_url: Option<&str>,
) -> Result<RangeFiles> {
    let mut left: Vec<Option<PackRange>> = group.into_iter().map(Some).collect();
    let mut files = Vec::new();
    if let (Some(url), true) = (batch_url, left.len() > 1) {
        match fetch_batch(client, url, &left).await {
            Ok(answered) => {
                for (place, bytes) in answered {
                    if let Some(range) = left.get_mut(place).and_then(Option::take) {
                        files.extend(cut(&range, &bytes)?);
                    }
                }
            }
            Err(error) => crate::output::vlog(&format!(
                "pull: a batch of {} range(s) failed ({error}); fetching them one by one",
                left.len()
            )),
        }
    }
    for range in left.into_iter().flatten() {
        files.extend(fetch(client, &range).await?);
    }
    Ok(files)
}

/// The ranges a batch answered with, by their place in the request.
async fn fetch_batch(
    client: &reqwest::Client,
    url: &str,
    ranges: &[Option<PackRange>],
) -> Result<Vec<(usize, Vec<u8>)>> {
    let ranges: Vec<&PackRange> = ranges.iter().flatten().collect();
    let urls: Vec<&str> = ranges.iter().map(|r| r.download_url.as_str()).collect();
    let response = client
        .post(url)
        .json(&serde_json::json!({ "urls": urls }))
        .send()
        .await
        .map_err(|e| OakError::Http(e.to_string()))?;
    if !response.status().is_success() {
        return Err(OakError::Server(format!("HTTP {}", response.status())));
    }
    let cap = ranges.iter().map(|range| range.len + 8).sum();
    let body = crate::http::bytes_capped(response, cap, "packed files").await?;
    read_batch(&body)
}

/// A batch's answer: `[u32 BE place][u32 BE length][bytes]` per range.
fn read_batch(mut body: &[u8]) -> Result<Vec<(usize, Vec<u8>)>> {
    let cut_short = || OakError::Server("a batch of packed files was cut short".to_string());
    let mut out = Vec::new();
    while !body.is_empty() {
        let (head, rest) = body.split_first_chunk::<8>().ok_or_else(cut_short)?;
        let word = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().expect("4 bytes"));
        let (place, len) = (word(0) as usize, word(4) as usize);
        if rest.len() < len {
            return Err(cut_short());
        }
        let (bytes, rest) = rest.split_at(len);
        out.push((place, bytes.to_vec()));
        body = rest;
    }
    Ok(out)
}

/// The files of `range` out of its downloaded `bytes`.
fn cut(range: &PackRange, bytes: &[u8]) -> Result<RangeFiles> {
    if bytes.len() as u64 != range.len {
        return Err(OakError::Server(format!(
            "a range of packed files came back as {} bytes, the server said {}",
            bytes.len(),
            range.len
        )));
    }
    range
        .files
        .iter()
        .map(|file| {
            let start = usize::try_from(file.offset).ok();
            let end = start.and_then(|start| start.checked_add(file.len as usize));
            match (start, end) {
                (Some(start), Some(end)) if end <= bytes.len() => {
                    Ok((file.hash.clone(), bytes[start..end].to_vec()))
                }
                _ => Err(OakError::Server(format!(
                    "the server placed file {} outside its range of packed files",
                    file.hash
                ))),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use oak_core::protocol::PackRangeFile;

    fn range(len: u64, files: &[(&str, u64, u32)]) -> PackRange {
        PackRange {
            download_url: String::new(),
            len,
            files: files
                .iter()
                .map(|(hash, offset, len)| PackRangeFile {
                    hash: (*hash).to_string(),
                    offset: *offset,
                    len: *len,
                })
                .collect(),
        }
    }

    #[test]
    fn a_range_is_cut_into_its_files() {
        let files = cut(&range(6, &[("a", 0, 2), ("b", 2, 4)]), b"aabbbb").unwrap();
        assert_eq!(
            files,
            vec![
                ("a".to_string(), b"aa".to_vec()),
                ("b".to_string(), b"bbbb".to_vec())
            ]
        );
    }

    #[test]
    fn only_small_downloads_from_the_server_itself_share_its_connection() {
        let at = |url: &str, len: u64| PackRange {
            download_url: url.to_string(),
            ..range(len, &[])
        };
        let here = "https://oak.example/api/pack-range/1/2?start=0";
        let remote = "https://oak.example";
        assert!(small_and_from(&[at(here, 1000)], None, remote));
        assert!(small_and_from(
            &[at(here, 1000)],
            Some("https://oak.example:443/api/pack-range/batch"),
            remote
        ));
        // Another host, port or scheme is another connection.
        for other in [
            "https://cdn.example/x",
            "https://oak.example:8443/x",
            "http://oak.example/x",
            "not a url",
        ] {
            assert!(!small_and_from(&[at(other, 1)], None, remote), "{other}");
            assert!(!small_and_from(&[at(here, 1)], Some(other), remote));
        }
        assert!(!small_and_from(
            &[at(here, API_CONNECTION_BYTES), at(here, 1)],
            None,
            remote
        ));
    }

    #[test]
    fn small_ranges_are_asked_for_together() {
        let ranges = |lens: &[u64]| lens.iter().map(|len| range(*len, &[])).collect::<Vec<_>>();
        let sizes = |groups: Vec<Vec<PackRange>>| groups.iter().map(Vec::len).collect::<Vec<_>>();
        let lens = [vec![1000; 100], vec![BATCH_RANGE_BYTES + 1], vec![5]].concat();
        assert_eq!(sizes(plan(ranges(&lens), Some("u"))), [64, 1, 37]);
        assert_eq!(sizes(plan(ranges(&[1, 2]), None)), [1, 1]);
        let full = vec![BATCH_RANGE_BYTES; 17];
        assert_eq!(sizes(plan(ranges(&full), Some("u"))), [16, 1]);
    }

    #[test]
    fn a_batch_reads_back_or_is_refused() {
        let body = [
            &[0, 0, 0, 3, 0, 0, 0, 2][..],
            b"hi",
            &[0, 0, 0, 1, 0, 0, 0, 0],
        ]
        .concat();
        assert_eq!(
            read_batch(&body).unwrap(),
            vec![(3, b"hi".to_vec()), (1, Vec::new())]
        );
        assert!(read_batch(&body[..9]).is_err());
        assert!(read_batch(&body[..5]).is_err());
    }

    #[test]
    fn a_short_answer_or_a_file_past_the_end_is_refused() {
        assert!(cut(&range(6, &[("a", 0, 2)]), b"aabbb").is_err());
        assert!(cut(&range(6, &[("a", 4, 4)]), b"aabbbb").is_err());
        assert!(cut(&range(6, &[("a", u64::MAX, 4)]), b"aabbbb").is_err());
    }
}
