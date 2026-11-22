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
    fn a_short_answer_or_a_file_past_the_end_is_refused() {
        assert!(cut(&range(6, &[("a", 0, 2)]), b"aabbb").is_err());
        assert!(cut(&range(6, &[("a", 4, 4)]), b"aabbbb").is_err());
        assert!(cut(&range(6, &[("a", u64::MAX, 4)]), b"aabbbb").is_err());
    }
}
