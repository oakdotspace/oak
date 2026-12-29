//! A working-tree file's bytes, in memory or read from the store as they
//! are used, so that writing a file doesn't need memory for all of it.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use oak_core::{Hash, OakError, Repository, Result, LARGE_FILE_THRESHOLD, MAX_TEXT_DIFF_BYTES};

pub(crate) enum Content<'a> {
    Bytes(Cow<'a, [u8]>),
    /// A large file, unencrypted.
    Stored {
        repo: &'a dyn Repository,
        hash: &'a Hash,
        size: u64,
    },
}

impl<'a> Content<'a> {
    /// The stored blob `hash` as the working tree holds it at `path`; `None`
    /// when it isn't stored.
    pub(crate) fn of_entry(
        repo: &'a dyn Repository,
        path: &str,
        hash: &'a Hash,
    ) -> Result<Option<Self>> {
        match repo.get_blob_size(hash)? {
            Some(size) if size >= LARGE_FILE_THRESHOLD && !repo.encrypts(path)? => {
                Ok(Some(Content::Stored { repo, hash, size }))
            }
            Some(_) => Ok(repo
                .worktree_content(path, hash)?
                .map(|bytes| Content::Bytes(bytes.into()))),
            None => Ok(None),
        }
    }

    pub(crate) fn len(&self) -> u64 {
        match self {
            Content::Bytes(bytes) => bytes.len() as u64,
            Content::Stored { size, .. } => *size,
        }
    }

    /// Bytes this holds in memory.
    pub(crate) fn held(&self) -> usize {
        match self {
            Content::Bytes(bytes) => bytes.len(),
            Content::Stored { .. } => 0,
        }
    }

    pub(crate) fn reader(&self) -> Result<Box<dyn Read + Send + '_>> {
        Ok(match self {
            Content::Bytes(bytes) => Box::new(&bytes[..]),
            Content::Stored { repo, hash, .. } => {
                repo.blob_reader(hash)?
                    .ok_or_else(|| OakError::BlobNotFound(hash.to_string()))?
                    .1
            }
        })
    }

    pub(crate) fn write_to(&self, writer: &mut dyn Write) -> Result<()> {
        if let Content::Bytes(bytes) = self {
            return Ok(writer.write_all(bytes)?);
        }
        let written = io::copy(&mut self.reader()?, writer)?;
        if written != self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected {} bytes of content, got {written}", self.len()),
            )
            .into());
        }
        Ok(())
    }

    /// All of it, in memory: for a symlink's target, never large.
    pub(crate) fn bytes(&self) -> Result<Cow<'_, [u8]>> {
        if let Content::Bytes(bytes) = self {
            return Ok(Cow::Borrowed(bytes));
        }
        let mut bytes = Vec::new();
        self.reader()?.read_to_end(&mut bytes)?;
        Ok(bytes.into())
    }

    /// Whether `file`, read from where it stands to its end, holds this.
    pub(crate) fn matches(&self, file: &mut dyn Read) -> Result<bool> {
        let mut reader = self.reader()?;
        let mut expected = vec![0u8; 64 * 1024];
        let mut actual = vec![0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut expected)?;
            if read == 0 {
                return Ok(file.read(&mut actual[..1])? == 0);
            }
            match file.read_exact(&mut actual[..read]) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(error) => return Err(error.into()),
            }
            if expected[..read] != actual[..read] {
                return Ok(false);
            }
        }
    }
}

impl<'a> From<&'a [u8]> for Content<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Content::Bytes(bytes.into())
    }
}

/// The hash the file at `file` would be stored under at `path`.
pub(crate) fn hash_file(repo: &dyn Repository, path: &str, file: &Path) -> Result<Hash> {
    repo.worktree_reader_hash(path, &mut File::open(file)?)
}

/// One version of a file being compared, not read yet.
pub(crate) enum Version<'a> {
    Empty,
    Bytes(&'a [u8]),
    Stored(&'a Hash),
    File(PathBuf),
}

impl Version<'_> {
    pub(crate) fn of(hash: Option<&Hash>) -> Version<'_> {
        hash.map_or(Version::Empty, Version::Stored)
    }

    /// Its size; `None` when it isn't there to read.
    fn size(&self, repo: &dyn Repository) -> Result<Option<u64>> {
        Ok(match self {
            Version::Empty => Some(0),
            Version::Bytes(bytes) => Some(bytes.len() as u64),
            Version::Stored(hash) => repo.get_blob_size(hash)?,
            Version::File(path) => Some(path.metadata()?.len()),
        })
    }

    /// [`oak_core::is_binary`], a piece at a time.
    fn is_binary(&self, repo: &dyn Repository) -> Result<bool> {
        match self {
            Version::Empty => Ok(false),
            Version::Bytes(bytes) => Ok(oak_core::is_binary(bytes)),
            Version::Stored(hash) => stored_is_binary(repo, hash),
            Version::File(path) => reads_binary(&mut File::open(path)?),
        }
    }
}

fn reads_binary(reader: &mut dyn Read) -> Result<bool> {
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        match reader.read(&mut buffer)? {
            0 => return Ok(false),
            read if oak_core::is_binary(&buffer[..read]) => return Ok(true),
            _ => {}
        }
    }
}

/// Whether the stored blob `hash` is binary; `false` when it isn't stored.
pub(crate) fn stored_is_binary(repo: &dyn Repository, hash: &Hash) -> Result<bool> {
    match repo.blob_reader(hash)? {
        Some((_, mut reader)) => reads_binary(&mut reader),
        None => Ok(false),
    }
}

/// What a diff says instead of showing a change with a side too large to
/// show, found without holding either side in memory. `None` for one to be
/// read and shown.
pub(crate) fn large_change_notice(
    repo: &dyn Repository,
    path: &str,
    old: &Version<'_>,
    new: &Version<'_>,
    force_text: bool,
) -> Result<Option<String>> {
    let (Some(old_size), Some(new_size)) = (old.size(repo)?, new.size(repo)?) else {
        return Ok(None);
    };
    // An encrypted blob's bytes don't say what it holds.
    if old_size.max(new_size) <= MAX_TEXT_DIFF_BYTES as u64 || repo.codec()?.is_some() {
        return Ok(None);
    }
    Ok(oak_core::diff::notice_for(
        path,
        old.is_binary(repo)? || new.is_binary(repo)?,
        old_size,
        new_size,
        (!force_text).then_some(MAX_TEXT_DIFF_BYTES),
    ))
}

/// The start of the file at `path`, as [`Repository::readable_start`] gives
/// a blob's.
pub(crate) fn file_start(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let mut start = Vec::new();
    File::open(path)?
        .take(max as u64 + 1)
        .read_to_end(&mut start)?;
    Ok(start)
}
