//! Wire protocol. Every request opens a fresh bidirectional QUIC stream:
//! the client writes one length-prefixed JSON request and finishes its side,
//! the server answers with one or more length-prefixed JSON frames. A chunk
//! response is followed by the chunk's bytes in 1 MiB blocks, each block
//! followed by its 32-byte BLAKE3 hash, so the receiver can verify and save
//! progress block by block and resume a chunk part-way through.

use anyhow::{bail, Context, Result};
use iroh::endpoint::{RecvStream, SendStream};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const ALPN: &[u8] = b"relayless/1";
pub const PROTOCOL_VERSION: u32 = 2;
/// Unit of verification and resumable progress inside a chunk.
pub const BLOCK: u64 = 1024 * 1024;
/// Largest JSON frame we accept (directory listings are paginated well below this).
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
/// Largest chunk a peer may request.
pub const MAX_CHUNK: u64 = 64 * 1024 * 1024;
/// Largest page of a directory listing.
pub const MAX_LIST_PAGE: u32 = 1000;
/// Largest recursive walk (number of files) for a folder download.
pub const MAX_WALK_FILES: usize = 50_000;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Request {
    Hello {
        v: u32,
        token: Option<String>,
        device_name: String,
    },
    List {
        share: String,
        path: Vec<String>,
        offset: u32,
        limit: u32,
    },
    Walk {
        share: String,
        path: Vec<String>,
    },
    Stat {
        share: String,
        path: Vec<String>,
    },
    Chunk {
        share: String,
        path: Vec<String>,
        size: u64,
        mtime_ms: i64,
        chunk_size: u64,
        index: u64,
        /// Byte offset inside the chunk to start from (a multiple of BLOCK).
        #[serde(default)]
        from: u64,
        /// Bytes of this file the receiver already has, so the sender can
        /// show real progress. Older receivers leave it out.
        #[serde(default)]
        have: Option<u64>,
    },
    /// Sent by the receiver after a file is complete and verified, so the
    /// sender can keep its own history entry. Older senders reject it,
    /// which is harmless.
    Receipt {
        share: String,
        path: Vec<String>,
        size: u64,
        job: String,
        fingerprint: String,
        started_at: i64,
        finished_at: i64,
        active_ms: u64,
        direct_bytes: u64,
        relay_bytes: u64,
        peak_bps: f64,
        blocks: u64,
    },
    /// Upload a file into a share (needs upload permission). `path` is the
    /// destination including the file name; missing folders are created.
    /// The owner answers `PutReady { have }` with the bytes it already holds
    /// from an earlier attempt (a multiple of BLOCK). The client then sends
    /// the rest as `[block][BLAKE3(block)]` per BLOCK and finishes its side;
    /// the owner answers `Created { name }` with the final name (renamed
    /// " (n)" if taken; an upload never replaces an existing file).
    /// Older owners don't know it and drop the stream.
    Put {
        share: String,
        path: Vec<String>,
        size: u64,
        mtime_ms: i64,
    },
    /// Forget the partial data of an upload that won't be continued.
    PutAbort {
        share: String,
        path: Vec<String>,
        size: u64,
        mtime_ms: i64,
    },
    /// Create a folder (needs upload permission). With `unique`, a taken
    /// name gets " (n)" and the answer names the folder actually created.
    Mkdir {
        share: String,
        path: Vec<String>,
        #[serde(default)]
        unique: bool,
    },
    /// Delete a file or folder this device uploaded (needs upload
    /// permission). Folders only if everything inside was uploaded by it.
    Delete {
        share: String,
        path: Vec<String>,
    },
    /// Sent by the receiver once per connection: its own public IP (None if
    /// unknown or it doesn't share it). The owner answers `Addr` with its
    /// own, so each side can place the other on the map even over a relay.
    /// Only devices with access get an answer. Older owners drop the stream.
    Addr { ip: Option<String> },
    /// List the given files and folders as one package (see `pack.rs`). The
    /// owner answers `PackList` with the first page and keeps the list in
    /// memory. Only sent to owners whose Hello said `pack`.
    PackOpen { share: String, items: Vec<Vec<String>> },
    /// Another page of a package's list, starting at entry `offset`. An
    /// offset at or past the end asks only whether the owner still has it.
    PackPage { share: String, pack: String, offset: u64 },
    /// Hands a package's list back to an owner that no longer has it (it was
    /// restarted). Followed on the same stream by `total` entries in frames
    /// of `Vec<PackEntry>`. Answered with `PackReady`.
    PackRestore { share: String, items: Vec<Vec<String>>, total: u64 },
    /// One chunk of a package: `Response::Chunk` and then, per block, a
    /// header (see `PackBlock`), the stored bytes and the BLAKE3 hash of the
    /// original bytes. Offsets count original bytes.
    PackChunk {
        share: String,
        pack: String,
        chunk_size: u64,
        index: u64,
        from: u64,
        have: u64,
    },
}

/// One file or empty folder of a package.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PackEntry {
    /// Path inside the share.
    #[serde(rename = "p")]
    pub path: Vec<String>,
    /// Which of the requested items it belongs to.
    #[serde(rename = "i")]
    pub item: u32,
    #[serde(rename = "s", default)]
    pub size: u64,
    #[serde(rename = "m", default)]
    pub mtime_ms: i64,
    #[serde(rename = "d", default)]
    pub dir: bool,
}

/// Largest package (files and empty folders over all items).
pub const MAX_PACK_ENTRIES: usize = 250_000;
/// A page of a package's list ends after this many path bytes or entries,
/// which keeps it well below `MAX_FRAME`.
const PACK_PAGE_BYTES: usize = 512 * 1024;
const PACK_PAGE_ENTRIES: usize = 8_000;

/// How many entries from `offset` go into one page (at least one).
pub fn pack_page_len(entries: &[PackEntry], offset: usize) -> usize {
    let mut bytes = 0;
    let mut n = 0;
    for e in entries.iter().skip(offset).take(PACK_PAGE_ENTRIES) {
        bytes += e.path.iter().map(|c| c.len() + 3).sum::<usize>() + 48;
        if n > 0 && bytes > PACK_PAGE_BYTES {
            break;
        }
        n += 1;
    }
    n
}

/// Header of one block of a package chunk: flags, number of skipped files,
/// stored length, then the skipped files' entry numbers (u32 each).
#[derive(Debug, Clone, PartialEq)]
pub struct PackBlock {
    /// Stored as one zstd frame; otherwise the original bytes.
    pub zstd: bool,
    pub stored: u32,
    /// Files in this block that could not be read as listed (changed, locked
    /// or gone). Their bytes are zeros and they are fetched separately.
    pub skipped: Vec<u32>,
}

pub const PACK_HEAD: usize = 9;

impl PackBlock {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(PACK_HEAD + self.skipped.len() * 4);
        b.push(self.zstd as u8);
        b.extend((self.skipped.len() as u32).to_be_bytes());
        b.extend(self.stored.to_be_bytes());
        for i in &self.skipped {
            b.extend(i.to_be_bytes());
        }
        b
    }

    /// Checks the fixed part for a block of `n` original bytes that touches
    /// at most `files` files. Returns (zstd, skipped count, stored length).
    pub fn decode_head(h: &[u8; PACK_HEAD], n: usize, files: usize) -> Result<(bool, usize, usize)> {
        let skipped = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
        let stored = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) as usize;
        let ok = match h[0] {
            0 => stored == n,
            1 => stored > 0 && stored < n,
            _ => false,
        };
        if !ok || skipped > files {
            bail!("invalid package block");
        }
        Ok((h[0] == 1, skipped, stored))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HelloStatus {
    Approved,
    Pending,
    Denied,
    InvalidInvite,
    Expired,
    Revoked,
    UsedUp,
    Unsupported,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WireShare {
    pub id: String,
    pub name: String,
    /// "download", "upload" or "both". Older owners leave it out, which
    /// means download only.
    #[serde(default)]
    pub perm: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HelloResp {
    pub status: HelloStatus,
    pub sender_name: String,
    pub shares: Vec<WireShare>,
    pub message: Option<String>,
    /// This device can send folders as one package. Absent from older owners.
    #[serde(default)]
    pub pack: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WireEntry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime_ms: i64,
    /// Uploaded by the device asking, so it may delete it.
    #[serde(default)]
    pub mine: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WalkFile {
    pub path: Vec<String>,
    pub size: u64,
    pub mtime_ms: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrCode {
    Denied,
    NotFound,
    SourceChanged,
    RelayBlocked,
    BadRequest,
    Io,
    InUse,
    /// The sender paused this file for this receiver; ask again later.
    /// Older receivers can't parse it and treat it as a network error, which
    /// also makes them retry.
    Paused,
    /// The owner doesn't have this package's list (any more); hand it back
    /// with `PackRestore`. Only sent in answer to package requests.
    PackUnknown,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "r", rename_all = "snake_case")]
pub enum Response {
    Hello(HelloResp),
    List {
        entries: Vec<WireEntry>,
        total: u64,
        /// The asking device's current permission for the share, so it
        /// notices changes without reconnecting. Absent from older owners.
        #[serde(default)]
        perm: Option<String>,
    },
    Walk { files: Vec<WalkFile>, truncated: bool },
    Stat { size: u64, mtime_ms: i64, dir: bool },
    Chunk { len: u64 },
    PutReady { have: u64 },
    Created {
        name: String,
        /// For a finished upload: BLAKE3 of the whole saved file, so both
        /// devices keep the same fingerprint in their history.
        #[serde(default)]
        fingerprint: Option<String>,
    },
    Ack,
    Addr { ip: Option<String> },
    PackList {
        pack: String,
        /// Entries and bytes in the whole package.
        total: u64,
        size: u64,
        entries: Vec<PackEntry>,
        /// Names of folders cut short at `MAX_WALK_FILES`.
        #[serde(default)]
        cut: Vec<String>,
        /// Some of the files or folders whose names can't be transferred.
        #[serde(default)]
        unusable: Vec<String>,
    },
    PackReady { pack: String },
    Error { code: ErrCode, message: String },
}

impl Response {
    pub fn err(code: ErrCode, message: impl Into<String>) -> Self {
        Response::Error { code, message: message.into() }
    }
}

/// Error surfaced to the receiver when the sender rejects a request.
#[derive(Debug, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct RemoteError {
    pub code: ErrCode,
    pub message: String,
}

pub async fn write_frame<T: Serialize>(send: &mut SendStream, value: &T) -> Result<()> {
    let buf = serde_json::to_vec(value)?;
    if buf.len() > MAX_FRAME {
        bail!("frame too large");
    }
    send.write_all(&(buf.len() as u32).to_be_bytes()).await?;
    send.write_all(&buf).await?;
    Ok(())
}

pub async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await.context("reading frame length")?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("peer sent oversized frame ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.context("reading frame body")?;
    Ok(serde_json::from_slice(&buf).context("decoding frame")?)
}

/// Hash recorded for a finished chunk: BLAKE3 over its block hashes.
pub fn chunk_hash_from_blocks(blocks: &[[u8; 32]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"relayless-chunk-v2");
    for b in blocks {
        h.update(b);
    }
    *h.finalize().as_bytes()
}

/// Validates path components received from the network: no traversal,
/// no separators, no drive prefixes, no NUL, bounded length.
pub fn validate_components(path: &[String]) -> Result<()> {
    if path.len() > 128 {
        bail!("path too deep");
    }
    for c in path {
        if c.is_empty()
            || c == "."
            || c == ".."
            || c.len() > 255
            || c.contains(['/', '\\', ':', '\0'])
        {
            bail!("invalid path component");
        }
    }
    Ok(())
}
