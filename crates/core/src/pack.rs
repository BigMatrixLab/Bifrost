//! Packages: selected folders and files sent as one continuous transfer.
//!
//! A package is a list of files in a fixed order, treated as one long file.
//! The sender keeps only that list in memory and reads blocks straight from
//! the original files, across file boundaries; nothing is written on its
//! side. Each block is compressed when that makes it smaller and sent as it
//! is otherwise. Offsets, saved progress and hashes always refer to the
//! original bytes.
//!
//! The receiver writes the blocks into separate files inside a hidden
//! working folder next to the destination. After the final check the files
//! are moved to their places, so no second copy of the data is ever needed.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use iroh::EndpointId;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::db::{Db, JobRow, PackFileRow, ShareRow, PACK_OK, PACK_SKIPPED};
use crate::diag::{self, TransferDiag};
use crate::inner::Inner;
use crate::net::route_of;
use crate::proto::*;
use crate::receiver::{disk_err, JobError};
use crate::sender::{is_hidden_entry, resolve_below, resolve_in_share, unless_stopped};
use crate::util::{
    available_space, count_files, human_bytes, now_ms, open_source, read_exact_at, sanitize_filename, system_time_ms,
    write_all_at,
};

/// Chunk size of package downloads. Small enough that many chunks are in
/// flight on a long link from the start.
pub const PACK_CHUNK: u64 = 4 * 1024 * 1024;
/// Category of a package in the history ("ext" of a file entry).
pub const HISTORY_EXT: &str = "folder";

/// A sender forgets a package's list when it wasn't used for this long. The
/// receiver hands it back if it continues later.
const IDLE: Duration = Duration::from_secs(60 * 60);
/// Lists kept per receiver, and their entries together.
const MAX_PACKS_PER_PEER: usize = 16;
const MAX_ENTRIES_PER_PEER: usize = 2 * MAX_PACK_ENTRIES;
/// Largest total length of the paths in one list.
pub const MAX_PATH_BYTES: usize = 128 * 1024 * 1024;
/// How many left-out names a sender reports.
const MAX_UNUSABLE: usize = 20;

// ====================================================================== shared by both sides

/// Where each file's bytes are inside the package.
pub struct Layout {
    /// (offset in the package, length, entry number), without empty files.
    files: Vec<(u64, u64, u32)>,
    pub size: u64,
}

impl Layout {
    /// `None` if the sizes don't add up to a sane total.
    pub fn new<'a>(entries: impl Iterator<Item = &'a PackEntry>) -> Option<Layout> {
        let mut files = Vec::new();
        let mut size = 0u64;
        for (i, e) in entries.enumerate() {
            if e.size > 0 && !e.dir {
                files.push((size, e.size, i as u32));
                size = size.checked_add(e.size).filter(|s| *s <= i64::MAX as u64)?;
            }
        }
        Some(Layout { files, size })
    }

    /// The pieces of files that make up `n` bytes at `pos`:
    /// (index into `files`, offset in the file, range in the block).
    fn parts(&self, pos: u64, n: usize) -> impl Iterator<Item = (usize, u64, Range<usize>)> + '_ {
        let end = pos + n as u64;
        let first = self.files.partition_point(|(start, len, _)| start + len <= pos);
        self.files[first..].iter().enumerate().take_while(move |(_, (start, _, _))| *start < end).map(
            move |(k, (start, len, _))| {
                let a = pos.max(*start);
                let b = end.min(start + len);
                (first + k, a - start, (a - pos) as usize..(b - pos) as usize)
            },
        )
    }

    /// Entry numbers of the files with bytes in this block.
    pub fn entries_in(&self, pos: u64, n: usize) -> impl Iterator<Item = u32> + '_ {
        self.parts(pos, n).map(|(k, _, _)| self.files[k].2)
    }
}

/// Identifies a package's exact content list.
pub fn pack_id(share: &str, items: &[Vec<String>], entries: &[PackEntry]) -> String {
    fn put(h: &mut blake3::Hasher, b: &[u8]) {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    }
    fn put_path(h: &mut blake3::Hasher, p: &[String]) {
        h.update(&(p.len() as u64).to_le_bytes());
        for c in p {
            put(h, c.as_bytes());
        }
    }
    let mut h = blake3::Hasher::new();
    h.update(b"bifrost-pack-v1");
    put(&mut h, share.as_bytes());
    h.update(&(items.len() as u64).to_le_bytes());
    for i in items {
        put_path(&mut h, i);
    }
    for e in entries {
        put_path(&mut h, &e.path);
        h.update(&e.item.to_le_bytes());
        h.update(&e.size.to_le_bytes());
        h.update(&e.mtime_ms.to_le_bytes());
        h.update(&[e.dir as u8]);
    }
    h.finalize().to_hex().to_string()
}

/// Checks a list that came over the network: safe paths, each below the
/// item it belongs to, and a sane size.
pub fn check_list(items: &[Vec<String>], entries: &[PackEntry]) -> Result<Layout> {
    let bad = || anyhow::anyhow!("The package list is invalid.");
    if entries.len() > MAX_PACK_ENTRIES || items.is_empty() {
        return Err(bad());
    }
    for i in items {
        validate_components(i)?;
        if i.is_empty() {
            return Err(bad());
        }
    }
    let mut bytes = 0usize;
    for e in entries {
        validate_components(&e.path)?;
        bytes += e.path.iter().map(|c| c.len()).sum::<usize>();
        let item = items.get(e.item as usize).ok_or_else(bad)?;
        if !e.path.starts_with(item) || (e.dir && e.size > 0) || bytes > MAX_PATH_BYTES {
            return Err(bad());
        }
    }
    Layout::new(entries.iter()).ok_or_else(bad)
}

/// "MRI", or "MRI + 2 more".
pub fn label(items: &[Vec<String>]) -> String {
    let first = items.first().and_then(|i| i.last()).cloned().unwrap_or_default();
    match items.len() {
        0 | 1 => first,
        n => format!("{first} + {} more", n - 1),
    }
}

/// The label as a path: the folder the selection was made in, then the label.
pub fn label_path(items: &[Vec<String>]) -> Vec<String> {
    let mut p = items.first().cloned().unwrap_or_default();
    p.pop();
    p.push(label(items));
    p
}

pub fn history_name(label: &str, files: u64) -> String {
    format!("{label} ({})", count_files(files))
}

/// Stands in for a file path where the sender tracks what it sends. ':' is
/// never part of a real path (see `validate_components`).
pub fn key_path(id: &str) -> Vec<String> {
    vec![format!("pack:{id}")]
}

pub fn id_of_key(path: &[String]) -> Option<&str> {
    match path {
        [one] => one.strip_prefix("pack:"),
        _ => None,
    }
}

pub fn log_cut(inner: &Inner, name: &str) {
    inner.log("warning", &format!("\"{name}\" has too many files; only the first {MAX_WALK_FILES} were queued"), None);
}

// ====================================================================== sender

/// A package this device is sending: the list, nothing else.
pub struct SentPack {
    id: String,
    share: String,
    entries: Vec<PackEntry>,
    layout: Layout,
    items: Vec<Vec<String>>,
    pub label: String,
    pub files: u64,
    shrink: Shrink,
    used: Mutex<Instant>,
}

impl SentPack {
    fn new(share: &str, items: Vec<Vec<String>>, entries: Vec<PackEntry>, layout: Layout) -> SentPack {
        SentPack {
            id: pack_id(share, &items, &entries),
            share: share.to_string(),
            label: label(&items),
            files: entries.iter().filter(|e| !e.dir).count() as u64,
            entries,
            layout,
            items,
            shrink: Shrink::default(),
            used: Mutex::new(Instant::now()),
        }
    }
    pub fn size(&self) -> u64 {
        self.layout.size
    }
    pub fn label_path(&self) -> Vec<String> {
        label_path(&self.items)
    }
    pub fn history_name(&self) -> String {
        history_name(&self.label, self.files)
    }
}

/// Decides which blocks are worth compressing. After a few blocks in a row
/// that didn't shrink (photos, videos, archives), only 1 in 16 is tried.
#[derive(Default)]
struct Shrink {
    misses: AtomicU32,
    passed: AtomicU32,
}

impl Shrink {
    const MISSES: u32 = 4;
    const EVERY: u32 = 16;

    fn worth_trying(&self) -> bool {
        self.misses.load(Ordering::Relaxed) < Self::MISSES
            || self.passed.fetch_add(1, Ordering::Relaxed) % Self::EVERY == Self::EVERY - 1
    }

    /// The block compressed, if that saves at least 5%.
    fn compress(&self, c: &mut zstd::bulk::Compressor<'static>, block: &[u8], force: bool) -> Option<Vec<u8>> {
        if block.len() < 256 || !(force || self.worth_trying()) {
            return None;
        }
        // No room for more than 95% of the block: zstd gives up by itself.
        let mut out = vec![0u8; block.len() - block.len().div_ceil(20)];
        match c.compress_to_buffer(block, &mut out[..]) {
            Ok(n) => {
                self.misses.store(0, Ordering::Relaxed);
                out.truncate(n);
                Some(out)
            }
            Err(_) => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
}

type Listing = (Vec<PackEntry>, Vec<String>, Vec<String>);

/// Lists the files and empty folders of the selected items, with the same
/// rules as a folder walk. Also returns the names of folders cut short and
/// of things that had to be left out.
fn list(root: &Path, items: &[Vec<String>]) -> Result<Listing, Response> {
    let mut out: Vec<PackEntry> = Vec::new();
    let mut cut = Vec::new();
    let mut unusable: Vec<String> = Vec::new();
    let mut path_bytes = 0usize;
    let mut leave_out = |name: String| {
        if unusable.len() < MAX_UNUSABLE {
            unusable.push(name);
        }
    };
    for (n, item) in items.iter().enumerate() {
        let item_no = n as u32;
        let base = resolve_in_share(root, item)?;
        let meta = std::fs::metadata(&base).map_err(|_| Response::err(ErrCode::NotFound, "Not found."))?;
        if !meta.is_dir() {
            let mtime_ms = system_time_ms(meta.modified());
            out.push(PackEntry { path: item.clone(), item: item_no, size: meta.len(), mtime_ms, dir: false });
            continue;
        }
        let mut files = 0;
        let mut stack = vec![(base, item.clone())];
        'walk: while let Some((dir, path)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                leave_out(path.last().cloned().unwrap_or_default());
                continue;
            };
            let mut empty = true;
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                let name = e.file_name().to_string_lossy().to_string();
                if ft.is_symlink() || is_hidden_entry(&name, ft.is_file()) {
                    continue;
                }
                let mut p = path.clone();
                p.push(name);
                if validate_components(&p).is_err() {
                    leave_out(p.pop().unwrap_or_default());
                    continue;
                }
                empty = false;
                if ft.is_dir() {
                    stack.push((e.path(), p));
                } else if ft.is_file() {
                    let Ok(meta) = e.metadata() else { continue };
                    path_bytes += p.iter().map(|c| c.len()).sum::<usize>();
                    let mtime_ms = system_time_ms(meta.modified());
                    out.push(PackEntry { path: p, item: item_no, size: meta.len(), mtime_ms, dir: false });
                    files += 1;
                    if files >= MAX_WALK_FILES {
                        cut.push(item.last().cloned().unwrap_or_default());
                        break 'walk;
                    }
                }
                if out.len() + stack.len() > MAX_PACK_ENTRIES || path_bytes > MAX_PATH_BYTES {
                    return Err(Response::err(
                        ErrCode::BadRequest,
                        "That's too many files for one download. Select fewer folders at a time.",
                    ));
                }
            }
            if empty {
                out.push(PackEntry { path, item: item_no, size: 0, mtime_ms: 0, dir: true });
            }
        }
    }
    Ok((out, cut, unusable))
}

/// Answers `PackOpen`.
pub async fn open(inner: &Inner, peer: EndpointId, share: &ShareRow, items: Vec<Vec<String>>) -> Response {
    if items.is_empty() || items.iter().any(|i| i.is_empty()) {
        return Response::err(ErrCode::BadRequest, "Invalid path.");
    }
    let root = PathBuf::from(&share.root_path);
    let share_id = share.id.clone();
    let built = tokio::task::spawn_blocking(move || {
        let (entries, cut, unusable) = list(&root, &items)?;
        let layout = check_list(&items, &entries).map_err(|e| Response::err(ErrCode::BadRequest, e.to_string()))?;
        Ok::<_, Response>((SentPack::new(&share_id, items, entries, layout), cut, unusable))
    })
    .await;
    match built {
        Ok(Ok((p, cut, unusable))) => {
            let p = Arc::new(p);
            keep(inner, peer, p.clone());
            page_of(&p, 0, cut, unusable)
        }
        Ok(Err(r)) => r,
        Err(_) => Response::err(ErrCode::Io, "internal error"),
    }
}

fn page_of(p: &SentPack, offset: u64, cut: Vec<String>, unusable: Vec<String>) -> Response {
    let from = (offset.min(p.entries.len() as u64)) as usize;
    let n = pack_page_len(&p.entries, from);
    Response::PackList {
        pack: p.id.clone(),
        total: p.entries.len() as u64,
        size: p.layout.size,
        entries: p.entries[from..from + n].to_vec(),
        cut,
        unusable,
    }
}

/// Answers `PackPage`.
pub fn page(inner: &Inner, peer: EndpointId, share: &str, id: &str, offset: u64) -> Response {
    let p = match find(inner, peer, share, id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    // Past the end: a receiver about to fetch data asks if it may.
    if offset >= p.entries.len() as u64 {
        if let Some(r) = crate::sender::held_reply(inner, peer, share, &key_path(id)) {
            return r;
        }
    }
    page_of(&p, offset, vec![], vec![])
}

/// Answers `PackRestore`: takes back the list of a package this device sent
/// before. It gives no access of its own: every path is checked against the
/// share again when it is read.
pub async fn restore(
    inner: &Inner,
    peer: EndpointId,
    share: &str,
    items: Vec<Vec<String>>,
    total: u64,
    recv: &mut RecvStream,
) -> Result<Response> {
    if total > MAX_PACK_ENTRIES as u64 {
        let _ = recv.stop(VarInt::from_u32(1));
        return Ok(Response::err(ErrCode::BadRequest, "Invalid package."));
    }
    let mut entries: Vec<PackEntry> = Vec::new();
    let mut bytes = 0usize;
    while (entries.len() as u64) < total {
        let part: Vec<PackEntry> = tokio::time::timeout(Duration::from_secs(120), read_frame(recv)).await??;
        bytes += part.iter().flat_map(|e| &e.path).map(|c| c.len()).sum::<usize>();
        if part.is_empty() || (entries.len() + part.len()) as u64 > total || bytes > MAX_PATH_BYTES {
            let _ = recv.stop(VarInt::from_u32(1));
            return Ok(Response::err(ErrCode::BadRequest, "Invalid package."));
        }
        entries.extend(part);
    }
    let layout = match check_list(&items, &entries) {
        Ok(l) => l,
        Err(e) => return Ok(Response::err(ErrCode::BadRequest, e.to_string())),
    };
    let p = Arc::new(SentPack::new(share, items, entries, layout));
    let id = p.id.clone();
    keep(inner, peer, p);
    Ok(Response::PackReady { pack: id })
}

/// Stores a package's list, dropping this receiver's longest unused ones
/// when there are too many.
fn keep(inner: &Inner, peer: EndpointId, p: Arc<SentPack>) {
    let mut map = inner.packs.lock();
    let mut entries = p.entries.len();
    map.insert((peer, p.id.clone()), p.clone());
    let mut others: Vec<(Instant, usize, String)> = map
        .iter()
        .filter(|((who, id), _)| *who == peer && *id != p.id)
        .map(|((_, id), o)| (*o.used.lock(), o.entries.len(), id.clone()))
        .collect();
    others.sort_by(|a, b| b.0.cmp(&a.0));
    for (n, (_, len, id)) in others.into_iter().enumerate() {
        entries += len;
        if n + 2 > MAX_PACKS_PER_PEER || entries > MAX_ENTRIES_PER_PEER {
            map.remove(&(peer, id));
        }
    }
}

pub fn drop_idle(inner: &Inner) {
    inner.packs.lock().retain(|_, p| p.used.lock().elapsed() < IDLE);
}

pub fn find(inner: &Inner, peer: EndpointId, share: &str, id: &str) -> Result<Arc<SentPack>, Response> {
    match inner.packs.lock().get(&(peer, id.to_string())) {
        Some(p) if p.share == share => {
            *p.used.lock() = Instant::now();
            Ok(p.clone())
        }
        _ => Err(Response::err(ErrCode::PackUnknown, "The sender was restarted. Continuing in a moment.")),
    }
}

/// What a chunk stream keeps between blocks.
struct Reader {
    buf: Vec<u8>,
    zstd: zstd::bulk::Compressor<'static>,
    /// The file the last block ended in.
    open: Option<(usize, File)>,
}

/// Reads `n` bytes of the package at `pos` into `r.buf`. A file that isn't
/// exactly as listed any more, or can't be read, leaves zeros and is
/// returned: one bad file must not hold up all the others.
fn read_block(p: &SentPack, root: &Path, r: &mut Reader, pos: u64, n: usize) -> io::Result<Vec<u32>> {
    // Missing as a whole (drive unplugged) is an error, not a bad file.
    let root = std::fs::canonicalize(root)?;
    let mut bad = Vec::new();
    for (k, off, range) in p.layout.parts(pos, n) {
        let (_, len, idx) = p.layout.files[k];
        let e = &p.entries[idx as usize];
        let same = |f: &File| {
            f.metadata().is_ok_and(|m| m.is_file() && m.len() == len && system_time_ms(m.modified()) == e.mtime_ms)
        };
        let file = match r.open.take() {
            Some((i, f)) if i == k => Some(f),
            _ => resolve_below(&root, &e.path).ok().and_then(|path| open_source(&path).ok()).filter(|f| same(f)),
        };
        let part = &mut r.buf[range];
        // Checked again after reading, so a hash never covers two versions.
        match file {
            Some(f) if read_exact_at(&f, part, off).is_ok() && same(&f) => r.open = Some((k, f)),
            _ => {
                part.fill(0);
                bad.push(idx);
            }
        }
    }
    Ok(bad)
}

/// Sends one chunk of a package. Mirrors `sender::serve_chunk`.
#[allow(clippy::too_many_arguments)]
pub async fn serve_chunk(
    inner: &Arc<Inner>,
    peer: EndpointId,
    conn: &Connection,
    send: &mut SendStream,
    share: &ShareRow,
    pack: Arc<SentPack>,
    chunk_size: u64,
    index: u64,
    from: u64,
    have: u64,
    d: &TransferDiag,
) -> Result<()> {
    let size = pack.size();
    let offset = index.saturating_mul(chunk_size);
    let len = chunk_size.min(size.saturating_sub(offset));
    if !(64 * 1024..=MAX_CHUNK).contains(&chunk_size) || chunk_size % BLOCK != 0 || from % BLOCK != 0 || from >= len {
        d.error(diag::ErrCat::BadRequest);
        write_frame(send, &Response::err(ErrCode::BadRequest, "Invalid chunk request.")).await?;
        return Ok(());
    }
    let start_route = route_of(conn);
    d.observe_route(diag::route_label(&start_route.kind), start_route.rtt_ms);
    d.set_connection(conn);
    if inner.settings.read().direct_only() && !start_route.is_direct() {
        d.error(diag::ErrCat::RelayPathActive);
        write_frame(send, &Response::err(ErrCode::RelayBlocked, "The sender only allows direct connections.")).await?;
        return Ok(());
    }
    let root = PathBuf::from(&share.root_path);
    if !root.is_dir() {
        d.error(diag::ErrCat::SenderDiskRead);
        write_frame(send, &Response::err(ErrCode::Io, "The shared folder is missing on the sender's computer.")).await?;
        return Ok(());
    }
    let mut trace = diag::ChunkTrace::new(d.origin, index, None, from, Some(diag::route_label(&start_route.kind)));
    d.c.chunks_started.fetch_add(1, Ordering::Relaxed);
    if from > 0 {
        d.c.chunks_resumed.fetch_add(1, Ordering::Relaxed);
    }

    let stats = inner.upload_stats_for(peer);
    stats.begin(&pack.label);
    let of = inner.outgoing_for(peer, &share.id, &key_path(&pack.id), size);
    let _ = of.pack.set((pack.label_path(), pack.files));
    of.base.store(have.min(size), Ordering::Relaxed);
    of.since.store(0, Ordering::Relaxed);
    if have < size {
        // The same folders again: no longer the finished transfer it was.
        of.verified.store(false, Ordering::Relaxed);
    }
    of.active.fetch_add(1, Ordering::Relaxed);
    of.last_ms.store(now_ms(), Ordering::Relaxed);

    let mut cat: Option<diag::ErrCat> = None;
    let _active = d.streams.enter();
    let result: Result<()> = async {
        unless_stopped(send.stopped(), write_frame(send, &Response::Chunk { len: len - from })).await?;
        let mut r = Reader { buf: vec![0u8; BLOCK as usize], zstd: zstd::bulk::Compressor::new(1)?, open: None };
        let mut pos = offset + from;
        let end = offset + len;
        let mut blocks = 0u32;
        while pos < end {
            if of.held() {
                cat = Some(diag::ErrCat::Cancelled);
                send.reset(VarInt::from_u32(4)).ok();
                anyhow::bail!("paused or canceled on this side");
            }
            let n = ((end - pos) as usize).min(BLOCK as usize);
            let (p, root) = (pack.clone(), root.clone());
            let queued = Instant::now();
            let (back, block, read_d, hash_d) = tokio::task::spawn_blocking(move || {
                let t = Instant::now();
                let bad = read_block(&p, &root, &mut r, pos, n);
                let read_d = t.elapsed();
                let t = Instant::now();
                let block = bad.map(|skipped| {
                    let hash = *blake3::hash(&r.buf[..n]).as_bytes();
                    let small = p.shrink.compress(&mut r.zstd, &r.buf[..n], !skipped.is_empty());
                    let stored = small.as_ref().map_or(n, |s| s.len()) as u32;
                    (PackBlock { zstd: small.is_some(), stored, skipped }, small, hash)
                });
                (r, block, read_d, t.elapsed())
            })
            .await?;
            r = back;
            let pool_wait = queued.elapsed().saturating_sub(read_d + hash_d);
            d.stages.disk_read.record_bytes(read_d, n as u64);
            d.stages.hash.record_bytes(hash_d, n as u64);
            d.stages.blocking_queue.record(pool_wait);
            trace.disk_read(read_d);
            trace.hash(hash_d);
            trace.blocking_queue(pool_wait);
            let (head, small, hash) = match block {
                Ok(b) => b,
                Err(e) => {
                    cat = Some(diag::ErrCat::SenderDiskRead);
                    warn!("stopped sending a package: {e}");
                    send.reset(VarInt::from_u32(2)).ok();
                    return Err(e.into());
                }
            };
            let w = inner.upload_limiter.acquire(head.stored as usize).await;
            if !w.is_zero() {
                d.stages.limiter_wait.record_bytes(w, head.stored as u64);
                d.c.limiter_waits.fetch_add(1, Ordering::Relaxed);
                trace.limiter(w);
            }
            let t = Instant::now();
            let payload = small.as_deref().unwrap_or(&r.buf[..n]);
            let head_bytes = head.encode();
            let mut wrote = Ok(());
            for part in [&head_bytes[..], payload, &hash[..]] {
                wrote = unless_stopped(send.stopped(), send.write_all(part)).await;
                if wrote.is_err() {
                    break;
                }
            }
            d.stages.quic_write.record_bytes(t.elapsed(), n as u64);
            trace.quic_write(t.elapsed());
            if let Err(e) = wrote {
                cat = Some(diag::classify_write(&e));
                return Err(e.into());
            }
            let route = diag::route_label(crate::net::route_kind(conn));
            d.c.add_route_bytes(route, n as u64);
            d.c.bytes.fetch_add(n as u64, Ordering::Relaxed);
            d.c.blocks.fetch_add(1, Ordering::Relaxed);
            trace.block(n as u64);
            d.touch();
            *pack.used.lock() = Instant::now();
            stats.sent.fetch_add(head.stored as u64, Ordering::Relaxed);
            of.since.fetch_add(n as u64, Ordering::Relaxed);
            of.last_ms.store(now_ms(), Ordering::Relaxed);
            pos += n as u64;
            blocks += 1;
            if blocks % 8 == 0 && inner.settings.read().direct_only() && route != diag::Route::Direct {
                cat = Some(diag::ErrCat::RelayPathActive);
                send.reset(VarInt::from_u32(3)).ok();
                anyhow::bail!("route switched to relay");
            }
        }
        Ok(())
    }
    .await;
    stats.end(&pack.label);
    of.active.fetch_sub(1, Ordering::Relaxed);
    of.last_ms.store(now_ms(), Ordering::Relaxed);
    let (outcome, cat) = match &result {
        Ok(()) => ("completed", None),
        Err(e) => match cat.unwrap_or_else(|| diag::classify_anyhow(e)) {
            c @ (diag::ErrCat::PeerStopped | diag::ErrCat::Cancelled) => ("stopped", Some(c)),
            c => ("failed", Some(c)),
        },
    };
    if let (Some(c), "failed") = (cat, outcome) {
        d.error(c);
    }
    d.finish_chunk(trace.finish(outcome, cat, false));
    d.touch();
    result
}

// ====================================================================== receiver: working folder

pub fn work_dir_name(job_id: &str) -> String {
    format!(".bifrost-{job_id}.rlpack")
}

/// A package download's working folder, by name.
pub fn is_work_dir(name: &str) -> bool {
    name.starts_with(".bifrost-") && name.ends_with(".rlpack")
}

/// Deletes a job's unfinished data: its partial file or working folder.
pub async fn remove_partial(row: &JobRow) {
    let path = PathBuf::from(&row.temp_path);
    let pack = row.pack.is_some();
    let _ = tokio::task::spawn_blocking(move || {
        if pack {
            remove_work_dir(&path)
        } else {
            let _ = std::fs::remove_file(&path);
        }
    })
    .await;
}

fn remove_work_dir(dir: &Path) {
    // Only ever a folder this app made, whatever the database says.
    if !dir.file_name().is_some_and(|n| is_work_dir(&n.to_string_lossy())) {
        return;
    }
    for wait in [0, 100, 400, 1500] {
        std::thread::sleep(Duration::from_millis(wait));
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => warn!("can't delete the working folder yet: {e}"),
        }
    }
}

#[cfg(windows)]
fn hide(dir: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
    let w: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `w` is a NUL-terminated path that outlives the call.
    unsafe { SetFileAttributesW(w.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
}

/// The leading dot hides it.
#[cfg(not(windows))]
fn hide(_: &Path) {}

fn work_path(dir: &Path, idx: u32) -> PathBuf {
    dir.join((idx / 1000).to_string()).join(idx.to_string())
}

/// Files at least this big keep their space reserved and their handle open,
/// and are flushed to disk before progress is saved. Smaller ones may be
/// lost with the power; the final check finds them and fetches them again.
const BIG: u64 = BLOCK;
const MAX_OPEN: usize = 64;

/// The files of a package being received.
pub struct PackStore {
    dir: PathBuf,
    pub layout: Layout,
    open: Mutex<HashMap<usize, Arc<File>>>,
    dirty: Mutex<HashSet<usize>>,
}

/// Result of reading back a block.
pub enum ReadBack {
    Ok,
    /// These files are gone or incomplete.
    Missing(Vec<u32>),
}

impl PackStore {
    pub fn new(row: &JobRow, files: &[PackFileRow]) -> Result<PackStore, JobError> {
        let layout = Layout::new(files.iter().map(|f| &f.entry))
            .filter(|l| l.size == row.size)
            .ok_or_else(|| JobError::Fatal("The saved package list is damaged.".into()))?;
        Ok(PackStore {
            dir: PathBuf::from(&row.temp_path),
            layout,
            open: Default::default(),
            dirty: Default::default(),
        })
    }

    /// Creates the working folder, or checks that it is still there.
    pub fn prepare(db: &Db, row: &JobRow) -> Result<PackStore, JobError> {
        let fatal = |e: anyhow::Error| JobError::Fatal(e.to_string());
        let dir = PathBuf::from(&row.temp_path);
        let files = db.pack_files(&row.id).map_err(fatal)?;
        let store = PackStore::new(row, &files)?;
        if !dir.is_dir() {
            if row.verified_bytes > 0 {
                warn!("working folder of {} is missing; restarting its progress", row.id);
            }
            db.clear_chunks(&row.id).map_err(fatal)?;
            if let Some(free) = available_space(&dir) {
                if free < row.size.saturating_add(64 * 1024 * 1024) {
                    return Err(JobError::Disk(format!(
                        "Not enough free space: this download needs {}, but only {} is free.",
                        human_bytes(row.size),
                        human_bytes(free)
                    )));
                }
            }
            std::fs::create_dir_all(&dir).map_err(|e| disk_err(e, "creating the working folder"))?;
            hide(&dir);
        }
        for n in 0..files.len().div_ceil(1000) {
            std::fs::create_dir_all(dir.join(n.to_string())).map_err(|e| disk_err(e, "creating the working folder"))?;
        }
        Ok(store)
    }

    fn file(&self, k: usize, create: bool) -> io::Result<Arc<File>> {
        if let Some(f) = self.open.lock().get(&k) {
            return Ok(f.clone());
        }
        let (_, len, idx) = self.layout.files[k];
        let f = OpenOptions::new().read(true).write(true).create(create).truncate(false).open(work_path(&self.dir, idx))?;
        if len < BIG {
            return Ok(Arc::new(f));
        }
        if create && f.metadata()?.len() != len {
            f.set_len(len)?;
        }
        let f = Arc::new(f);
        let mut open = self.open.lock();
        if open.len() >= MAX_OPEN {
            if let Some(old) = open.keys().next().copied() {
                open.remove(&old);
            }
        }
        open.insert(k, f.clone());
        Ok(f)
    }

    pub fn write_at(&self, block: &[u8], pos: u64) -> io::Result<()> {
        for (k, off, range) in self.layout.parts(pos, block.len()) {
            write_all_at(&*self.file(k, true)?, &block[range], off)?;
            if self.layout.files[k].1 >= BIG {
                self.dirty.lock().insert(k);
            }
        }
        Ok(())
    }

    pub fn read_at(&self, block: &mut [u8], pos: u64) -> io::Result<ReadBack> {
        let mut missing = Vec::new();
        for (k, off, range) in self.layout.parts(pos, block.len()) {
            let (_, len, idx) = self.layout.files[k];
            let r = self.file(k, false).and_then(|f| {
                if f.metadata()?.len() != len {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                read_exact_at(&f, &mut block[range], off)
            });
            match r {
                Ok(()) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof) => missing.push(idx),
                Err(e) => return Err(e),
            }
        }
        Ok(if missing.is_empty() { ReadBack::Ok } else { ReadBack::Missing(missing) })
    }

    pub fn sync(&self) -> io::Result<()> {
        let dirty: Vec<usize> = self.dirty.lock().drain().collect();
        for k in dirty {
            self.file(k, false)?.sync_data()?;
        }
        Ok(())
    }
}

/// Restores a received block to its original `n` bytes in place. False if
/// that isn't possible; never produces more than `n` bytes.
pub fn unpack(buf: &mut [u8], stored: usize, n: usize) -> bool {
    match zstd::bulk::decompress(&buf[..stored], n) {
        Ok(v) if v.len() == n => {
            buf[..n].copy_from_slice(&v);
            true
        }
        _ => false,
    }
}

// ====================================================================== receiver: moving into place

/// Path of an entry below the download folder: from the selected item's own
/// name down, each part made safe for this system.
pub fn local_rel(items: &[Vec<String>], e: &PackEntry) -> PathBuf {
    let skip = items.get(e.item as usize).map_or(0, |i| i.len().saturating_sub(1));
    e.path.iter().skip(skip).map(|c| sanitize_filename(c)).collect()
}

/// Compares names like the file system does.
fn name_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(target_os = "linux") {
        s.into_owned()
    } else {
        s.to_lowercase()
    }
}

/// Chooses final paths. An existing folder is added to; an existing file is
/// never replaced, the new one gets " (n)".
struct Planner {
    taken: HashSet<String>,
    /// Folder below the download folder -> (real path, existed before).
    dirs: HashMap<PathBuf, (PathBuf, bool)>,
}

impl Planner {
    fn new(root: &Path) -> Planner {
        Planner { taken: HashSet::new(), dirs: HashMap::from([(PathBuf::new(), (root.to_path_buf(), true))]) }
    }

    fn dir(&mut self, rel: &Path) -> (PathBuf, bool) {
        if let Some(d) = self.dirs.get(rel) {
            return d.clone();
        }
        let (parent, there) = self.dir(rel.parent().unwrap_or(Path::new("")));
        let name = rel.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let mut path = parent.join(&name);
        let mut n = 1;
        while self.taken.contains(&name_key(&path)) || (there && path.exists() && !path.is_dir()) {
            path = parent.join(format!("{name} ({n})"));
            n += 1;
        }
        let d = (path.clone(), there && path.is_dir());
        self.dirs.insert(rel.to_path_buf(), d.clone());
        d
    }

    fn file(&mut self, rel: &Path) -> PathBuf {
        let (parent, there) = self.dir(rel.parent().unwrap_or(Path::new("")));
        let stem = rel.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let ext = rel.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let mut path = parent.join(format!("{stem}{ext}"));
        let mut n = 1;
        while self.taken.contains(&name_key(&path)) || (there && path.exists()) {
            path = parent.join(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        self.taken.insert(name_key(&path));
        path
    }
}

/// Retries for a moment when another program (a virus scanner, a search
/// index) holds the file.
fn patiently<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for wait in [20, 50, 100, 200, 400, 800, 1500] {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(32 | 33)) => {
                std::thread::sleep(Duration::from_millis(wait))
            }
            r => return r,
        }
    }
    f()
}

/// Moves the files of a finished, checked package to their final places and
/// creates its folders. The places are saved first, so this continues where
/// it stopped after a crash or pause. Returns the files that still have to
/// be downloaded on their own.
pub fn place_all(db: &Db, row: &JobRow, cancel: &CancellationToken) -> Result<Vec<PackFileRow>, JobError> {
    let fatal = |e: anyhow::Error| JobError::Fatal(e.to_string());
    let work = PathBuf::from(&row.temp_path);
    let root = work.parent().map(Path::to_path_buf).unwrap_or_default();
    let items = row.pack.as_ref().map(|p| p.items.clone()).unwrap_or_default();
    let mut files = db.pack_files(&row.id).map_err(fatal)?;
    let mut planner = Planner::new(&root);

    if !files.iter().any(|f| f.dest.is_some()) {
        let mut dests = Vec::new();
        // Folders first, so that a file never takes a folder's name.
        for f in &files {
            let rel = local_rel(&items, &f.entry);
            planner.dir(if f.entry.dir { &rel } else { rel.parent().unwrap_or(Path::new("")) });
        }
        planner.taken.extend(planner.dirs.values().map(|(p, _)| name_key(p)).collect::<Vec<_>>());
        for f in files.iter_mut().filter(|f| f.state == PACK_OK) {
            let rel = local_rel(&items, &f.entry);
            let dest = if f.entry.dir { planner.dir(&rel).0 } else { planner.file(&rel) };
            if !f.entry.dir && f.entry.size == 0 {
                File::create(work_path(&work, f.idx)).map_err(|e| disk_err(e, "creating an empty file"))?;
            }
            let dest = dest.to_string_lossy().to_string();
            f.dest = Some(dest.clone());
            dests.push((f.idx, dest));
        }
        db.set_pack_dests(&row.id, &dests).map_err(fatal)?;
    }

    let mut made: HashSet<PathBuf> = HashSet::new();
    let mut lost = Vec::new();
    for f in files.iter_mut().filter(|f| f.state == PACK_OK) {
        if cancel.is_cancelled() {
            return Err(JobError::Stopped);
        }
        let Some(dest) = f.dest.clone().map(PathBuf::from) else { continue };
        let dir = if f.entry.dir { dest.clone() } else { dest.parent().map(Path::to_path_buf).unwrap_or_default() };
        if !made.contains(&dir) {
            std::fs::create_dir_all(&dir).map_err(|e| disk_err(e, "creating a folder"))?;
            made.insert(dir);
        }
        if f.entry.dir {
            continue;
        }
        let from = work_path(&work, f.idx);
        match std::fs::metadata(&from) {
            Ok(m) if m.len() == f.entry.size => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound && dest.exists() => continue, // moved before a restart
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(disk_err(e, "moving files into place")),
            _ => {
                lost.push(f.idx);
                f.state = PACK_SKIPPED;
                continue;
            }
        }
        // Taken since the plan was made: choose another name.
        let dest = if dest.exists() {
            let other = crate::util::unique_path(&dest);
            db.set_pack_dests(&row.id, &[(f.idx, other.to_string_lossy().to_string())]).map_err(fatal)?;
            other
        } else {
            dest
        };
        if f.entry.mtime_ms > 0 {
            let when = UNIX_EPOCH + Duration::from_millis(f.entry.mtime_ms as u64);
            if let Err(e) = patiently(|| OpenOptions::new().write(true).open(&from)).and_then(|h| h.set_modified(when)) {
                warn!("can't set a file's modified date: {e}");
            }
        }
        patiently(|| match std::fs::rename(&from, &dest) {
            // The folder is a link to another drive.
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                std::fs::copy(&from, &dest)?;
                std::fs::remove_file(&from)
            }
            r => r,
        })
        .map_err(|e| disk_err(e, "moving files into place"))?;
    }
    if !lost.is_empty() {
        db.set_pack_state(&row.id, &lost, PACK_SKIPPED).map_err(fatal)?;
    }
    Ok(files.into_iter().filter(|f| f.state == PACK_SKIPPED).collect())
}

/// Removes the working folder of a finished package.
pub fn clean_up(row: &JobRow) {
    remove_work_dir(Path::new(&row.temp_path));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &[&str], size: u64, dir: bool) -> PackEntry {
        PackEntry { path: path.iter().map(|s| s.to_string()).collect(), item: 0, size, mtime_ms: 1, dir }
    }
    fn items(names: &[&str]) -> Vec<Vec<String>> {
        names.iter().map(|n| vec![n.to_string()]).collect()
    }
    fn random(n: usize, seed: u8) -> Vec<u8> {
        let mut v = vec![0; n];
        blake3::Hasher::new().update(&[seed]).finalize_xof().fill(&mut v);
        v
    }

    #[test]
    fn layout_finds_the_pieces_of_a_block() {
        let list = [e(&["a", "1"], 10, false), e(&["a", "empty"], 0, false), e(&["a", "d"], 0, true), e(&["a", "2"], 5, false), e(&["a", "3"], 100, false)];
        let l = Layout::new(list.iter()).unwrap();
        assert_eq!(l.size, 115);
        let parts = |pos, n| l.parts(pos, n).map(|(k, off, r)| (l.files[k].2, off, r)).collect::<Vec<_>>();
        assert_eq!(parts(0, 10), vec![(0, 0, 0..10)]);
        assert_eq!(parts(8, 10), vec![(0, 8, 0..2), (3, 0, 2..7), (4, 0, 7..10)]);
        assert_eq!(parts(10, 1), vec![(3, 0, 0..1)]);
        assert_eq!(parts(114, 1), vec![(4, 99, 0..1)]);
        assert!(Layout::new([e(&["a"], u64::MAX, false), e(&["b"], 2, false)].iter()).is_none(), "overflow");
    }

    #[test]
    fn unsafe_lists_are_refused() {
        let it = items(&["a"]);
        assert!(check_list(&it, &[e(&["a", "x"], 1, false)]).is_ok());
        for bad in [e(&["a", "..", "x"], 1, false), e(&["b", "x"], 1, false), e(&["a", "c:\\x"], 1, false), e(&["a", "x/y"], 1, false), e(&["a", "d"], 5, true)] {
            assert!(check_list(&it, &[bad.clone()]).is_err(), "{bad:?}");
        }
        assert!(check_list(&it, &[PackEntry { item: 7, ..e(&["a", "x"], 1, false) }]).is_err());
        assert!(check_list(&[], &[]).is_err());
    }

    #[test]
    fn compresses_only_what_shrinks() {
        let s = Shrink::default();
        let mut c = zstd::bulk::Compressor::new(1).unwrap();
        let text = b"the same words again and again. ".repeat(4096);
        let small = s.compress(&mut c, &text, false).expect("text shrinks");
        assert!(small.len() < text.len() / 10);
        let mut buf = small.clone();
        buf.resize(text.len(), 0);
        assert!(unpack(&mut buf, small.len(), text.len()));
        assert_eq!(buf, text);

        // Data that doesn't shrink goes as it is, and is soon rarely tested.
        let noise = random(128 * 1024, 1);
        for _ in 0..Shrink::MISSES {
            assert!(s.compress(&mut c, &noise, false).is_none());
        }
        let tried = (0..160).filter(|_| s.worth_trying()).count();
        assert_eq!(tried, 10);
        // One block that shrinks turns testing back on.
        assert!(s.compress(&mut c, &text, true).is_some());
        assert!(s.worth_trying() && s.worth_trying());
    }

    #[test]
    fn oversized_or_broken_blocks_are_refused() {
        let bomb = zstd::bulk::compress(&vec![0u8; 8 << 20], 1).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        buf[..bomb.len()].copy_from_slice(&bomb);
        assert!(!unpack(&mut buf, bomb.len(), 1 << 20), "expands past the block");
        assert!(!unpack(&mut random(1000, 2), 500, 1000), "not zstd");
        let head = |zstd, stored, skipped| {
            let b = PackBlock { zstd, stored, skipped }.encode();
            PackBlock::decode_head(b[..PACK_HEAD].try_into().unwrap(), 1000, 2)
        };
        assert_eq!(head(false, 1000, vec![4]).unwrap(), (false, 1, 1000));
        assert_eq!(head(true, 10, vec![]).unwrap(), (true, 0, 10));
        assert!(head(false, 999, vec![]).is_err());
        assert!(head(true, 1000, vec![]).is_err());
        assert!(head(true, u32::MAX, vec![]).is_err());
        assert!(head(false, 1000, vec![1, 2, 3]).is_err());
    }

    #[test]
    fn taken_names_get_numbers_and_folders_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("MRI")).unwrap();
        std::fs::write(root.join("MRI").join("a.txt"), "mine").unwrap();
        std::fs::write(root.join("Notes"), "a file with a folder's name").unwrap();
        let mut p = Planner::new(root);
        assert_eq!(p.file(Path::new("MRI/a.txt")), root.join("MRI").join("a (1).txt"));
        assert_eq!(p.file(Path::new("MRI/b.txt")), root.join("MRI").join("b.txt"));
        assert_eq!(p.file(Path::new("Notes/b.txt")), root.join("Notes (1)").join("b.txt"));
        assert_eq!(p.file(Path::new("new/x")), root.join("new").join("x"));
        assert_eq!(p.file(Path::new("new/x")), root.join("new").join("x (1)"));
        if cfg!(windows) {
            assert_eq!(p.file(Path::new("new/X")), root.join("new").join("X (2)"));
        }
    }

    #[test]
    fn labels() {
        assert_eq!(label(&items(&["MRI"])), "MRI");
        assert_eq!(label(&items(&["MRI", "b", "c"])), "MRI + 2 more");
        assert_eq!(label_path(&[vec!["scans".into(), "MRI".into()]]), ["scans", "MRI"]);
        assert_eq!(history_name("MRI", 1540), "MRI (1,540 files)");
        assert_eq!(id_of_key(&key_path("abc")), Some("abc"));
        assert_eq!(id_of_key(&["file".to_string()]), None);
    }

    #[test]
    fn only_working_folders_are_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let keep = tmp.path().join("photos");
        std::fs::create_dir(&keep).unwrap();
        remove_work_dir(&keep);
        assert!(keep.exists());
        let work = tmp.path().join(work_dir_name("abc"));
        std::fs::create_dir_all(work.join("0")).unwrap();
        remove_work_dir(&work);
        assert!(!work.exists());
    }
}
