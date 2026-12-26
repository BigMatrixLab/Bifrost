//! Folders sent as one package: contents, interruptions, and files that
//! change on the way.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use bifrost_core::*;

const MIB: usize = 1024 * 1024;

fn opts(dir: &Path, name: &str) -> CoreOptions {
    CoreOptions {
        data_dir: dir.join("data"),
        default_device_name: name.into(),
        default_download_dir: dir.join("downloads"),
        local_only: true,
        diagnostics: false,
        endpoint_hook: None,
    }
}

/// Bytes that don't compress, different for every seed.
fn noise(size: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; size];
    blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut out);
    out
}

fn put(path: PathBuf, data: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// Everything below a folder: relative path -> (hash, modified ms), folders as None.
fn tree(root: &Path) -> BTreeMap<String, Option<(String, u128)>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<(String, u128)>>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if p.is_dir() {
                out.insert(rel, None);
                walk(root, &p, out);
            } else {
                let ms = e.metadata().unwrap().modified().unwrap().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis();
                out.insert(rel, Some((blake3::hash(&std::fs::read(&p).unwrap()).to_hex().to_string(), ms)));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn dirs(names: &[&str]) -> Vec<DownloadItem> {
    names.iter().map(|n| DownloadItem { path: vec![n.to_string()], is_dir: true }).collect()
}

struct Pair {
    tmp: tempfile::TempDir,
    shared: PathBuf,
    dest: PathBuf,
    sender: Core,
    receiver: Core,
    share: ShareDto,
    peer: String,
}

fn auto_approve(sender: &Core) {
    let s = sender.clone();
    let mut rx = s.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(CoreEvent::AccessRequested(r)) => s.respond_access(&r.id, true).unwrap(),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    });
}

impl Pair {
    /// `fill` creates the shared folder's contents.
    async fn new(fill: impl FnOnce(&Path), old_sender: bool) -> Pair {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(std::env::var("TLOG").unwrap_or("bifrost_core=warn".into()))
            .try_init();
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        fill(&shared);
        let sender = Core::start(opts(&tmp.path().join("s"), "Sender")).await.unwrap();
        let receiver = Core::start(opts(&tmp.path().join("r"), "Receiver")).await.unwrap();
        sender.set_pack_support(!old_sender);
        auto_approve(&sender);
        let share = sender.create_share(shared.to_str().unwrap(), None).unwrap();
        receiver.add_peer_addr(sender.endpoint_addr());
        let inv = sender.create_invitation(&share.id, 3600, Some(1), true, false).await.unwrap();
        let peer = receiver.join(&inv.invite).await.unwrap().peer_id;
        let dest = tmp.path().join("dl");
        Pair { tmp, shared, dest, sender, receiver, share, peer }
    }

    fn limit(&self, mib_per_sec: u64) {
        let mut s = self.receiver.settings();
        s.download_limit_kbps = mib_per_sec * 1024;
        self.receiver.update_settings(s).unwrap();
    }

    async fn start(&self, items: Vec<DownloadItem>) -> Vec<String> {
        self.receiver
            .start_download(&self.peer, &self.share.id, items, Some(self.dest.to_string_lossy().to_string()))
            .await
            .unwrap()
    }

    /// No working folder or partial file left, and nothing added on the sender.
    fn assert_clean(&self) {
        for root in [&self.dest, &self.shared] {
            for name in tree(root).keys() {
                assert!(!name.contains(".rlpack") && !name.contains(".rlpart"), "left behind: {name}");
            }
        }
    }

    async fn stop(self) {
        self.receiver.shutdown().await;
        self.sender.shutdown().await;
    }
}

fn job(core: &Core, id: &str) -> JobSnapshot {
    core.list_jobs().unwrap().into_iter().find(|j| j.id == id).unwrap()
}

async fn wait_for(core: &Core, id: &str, what: &str, ok: impl Fn(&JobSnapshot) -> bool) -> JobSnapshot {
    let start = Instant::now();
    loop {
        let j = job(core, id);
        if ok(&j) {
            return j;
        }
        assert!(start.elapsed() < Duration::from_secs(90), "waiting for {what}: {:?} {:?} {}", j.status, j.error, j.verified_bytes);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn done(core: &Core, id: &str) -> JobSnapshot {
    wait_for(core, id, "completion", |j| j.status == JobStatus::Completed).await
}

fn work_dir(dest: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dest).ok()?.flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(".rlpack"))
}

/// Many files whose total is well above what is in flight at once.
fn many(shared: &Path) {
    for i in 0..220u64 {
        // Odd sizes, so files and blocks never line up.
        put(shared.join(format!("set/{:02}/{i:03}.dcm", i % 7)), noise(430_001 + i as usize * 13, i));
    }
    put(shared.join("set/large.bin"), noise(9 * MIB + 77, 999));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folders_arrive_identical_as_one_transfer() {
    let p = Pair::new(
        |s| {
            put(s.join("MRI/a.txt"), "the same words again and again. ".repeat(60_000));
            put(s.join("MRI/deep/er/still/b.bin"), noise(3 * MIB + 5, 1));
            put(s.join("MRI/deep/photo.jpg"), noise(700_000, 2));
            put(s.join("MRI/zero.txt"), "");
            put(s.join("MRI/磁共振/größe – ñ 🧠.txt"), "unicode");
            std::fs::create_dir_all(s.join("MRI/empty/inside")).unwrap();
            for i in 0..1500 {
                put(s.join(format!("Notes/{i}.txt")), format!("note {i}"));
            }
            put(s.join("single.bin"), noise(MIB, 3));
            put(s.join("not selected.txt"), "stay");
            // Old dates must survive.
            let f = std::fs::OpenOptions::new().write(true).open(s.join("MRI/a.txt")).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(1_234_567_890_123)).unwrap();
        },
        false,
    )
    .await;
    // Things that are already there stay as they are.
    put(p.dest.join("MRI/a.txt"), "my own file");
    put(p.dest.join("MRI/mine.txt"), "keep");
    let before = tree(&p.shared);

    let mut items = dirs(&["MRI", "Notes"]);
    items.push(DownloadItem { path: vec!["single.bin".into()], is_dir: false });
    let ids = p.start(items).await;
    assert_eq!(ids.len(), 1, "one transfer for the whole selection");
    let j = done(&p.receiver, &ids[0]).await;
    assert_eq!((j.display_name.as_str(), j.files), ("MRI + 2 more", 1506));

    let mut want = before.clone();
    want.remove("not selected.txt");
    let mut got = tree(&p.dest);
    let hash_of = |s: &str| blake3::hash(s.as_bytes()).to_hex().to_string();
    assert_eq!(got.remove("MRI/mine.txt").unwrap().unwrap().0, hash_of("keep"));
    let renamed = got.remove("MRI/a (1).txt").expect("new file got another name");
    assert_eq!(got.insert("MRI/a.txt".into(), renamed).unwrap().unwrap().0, hash_of("my own file"), "never overwritten");
    assert_eq!(got, want, "names, contents, dates and empty folders");
    assert_eq!(tree(&p.shared), before, "the sender's folder is untouched");
    p.assert_clean();

    // One entry everywhere, with the same fingerprint on both sides.
    let mine = p.receiver.list_history(0).unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].name, "MRI + 2 more (1,506 files)");
    let start = Instant::now();
    while p.sender.list_history(0).unwrap().is_empty() && start.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let theirs = p.sender.list_history(0).unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!((&theirs[0].name, &theirs[0].fingerprint), (&mine[0].name, &mine[0].fingerprint));
    let out = p.sender.list_outgoing();
    assert_eq!(out.len(), 1);
    assert_eq!((out[0].name.as_str(), out[0].files, out[0].status.as_str()), ("MRI + 2 more", 1506, "verified"));
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_empty_folders() {
    let p = Pair::new(|s| std::fs::create_dir_all(s.join("a/b/c")).unwrap(), false).await;
    let ids = p.start(dirs(&["a"])).await;
    done(&p.receiver, &ids[0]).await;
    assert!(p.dest.join("a/b/c").is_dir());
    p.assert_clean();
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_sender_gets_file_by_file_requests() {
    let p = Pair::new(
        |s| {
            for i in 0..5 {
                put(s.join(format!("set/sub/{i}.txt")), format!("{i}"));
            }
        },
        true,
    )
    .await;
    let ids = p.start(dirs(&["set"])).await;
    assert_eq!(ids.len(), 5);
    for id in &ids {
        assert_eq!(done(&p.receiver, id).await.files, 0);
    }
    assert_eq!(tree(&p.dest).len(), 7);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn survives_pauses_and_restarts_of_both_sides() {
    // Enough data that it can't finish before the last interruption, even
    // when the machine is busy and blocks are confirmed in bursts.
    let mut p = Pair::new(
        |s| {
            many(s);
            for i in 0..4 {
                put(s.join(format!("set/more/{i}.bin")), noise(40 * MIB + i, 2000 + i as u64));
            }
        },
        false,
    )
    .await;
    p.limit(16);
    let id = p.start(dirs(&["set"])).await.remove(0);
    let more = |v: u64| move |j: &JobSnapshot| j.verified_bytes >= v;

    // The receiver pauses.
    wait_for(&p.receiver, &id, "progress", more(8 << 20)).await;
    p.receiver.pause_job(&id).await.unwrap();
    let at = job(&p.receiver, &id).verified_bytes;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(job(&p.receiver, &id).verified_bytes, at, "no progress while paused");
    // The sender's shared folder holds nothing of ours; the receiver works in one hidden folder.
    assert!(work_dir(&p.dest).is_some());
    assert!(!p.dest.join("set").exists(), "nothing half-finished in sight");
    p.receiver.resume_job(&id).await.unwrap();

    // The sender pauses.
    wait_for(&p.receiver, &id, "progress", more(at + (2 << 20))).await;
    let out = p.sender.list_outgoing().remove(0);
    assert_eq!((out.name.as_str(), out.files), ("set", 225));
    p.sender.pause_outgoing(&out.id).unwrap();
    wait_for(&p.receiver, &id, "sender pause", |j| j.status == JobStatus::WaitingPeer).await;
    p.sender.resume_outgoing(&out.id).unwrap();

    // The sender loses its list in the middle.
    let at = job(&p.receiver, &id).verified_bytes;
    wait_for(&p.receiver, &id, "progress", more(at + (2 << 20))).await;
    p.sender.forget_sent_packs();

    // The sender restarts.
    let at = job(&p.receiver, &id).verified_bytes;
    wait_for(&p.receiver, &id, "progress after a lost list", more(at + (2 << 20))).await;
    p.sender.shutdown().await;
    p.sender = Core::start(opts(&p.tmp.path().join("s"), "Sender")).await.unwrap();
    p.receiver.add_peer_addr(p.sender.endpoint_addr());

    // The receiver restarts.
    let at = job(&p.receiver, &id).verified_bytes;
    wait_for(&p.receiver, &id, "progress after a sender restart", more(at + (2 << 20))).await;
    p.receiver.shutdown().await;
    p.receiver = Core::start(opts(&p.tmp.path().join("r"), "Receiver")).await.unwrap();
    p.receiver.add_peer_addr(p.sender.endpoint_addr());
    let j = job(&p.receiver, &id);
    assert!(j.verified_bytes >= at, "progress kept: {} of {at}", j.verified_bytes);
    assert_ne!(j.status, JobStatus::Completed, "interrupted before the end");
    p.limit(0);

    done(&p.receiver, &id).await;
    assert_eq!(tree(&p.dest), tree(&p.shared));
    p.assert_clean();
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_and_deleted_working_files_are_fetched_again() {
    let p = Pair::new(many, false).await;
    p.limit(25);
    let id = p.start(dirs(&["set"])).await.remove(0);
    wait_for(&p.receiver, &id, "progress", |j| j.verified_bytes >= 60 << 20).await;
    p.receiver.pause_job(&id).await.unwrap();
    let work = work_dir(&p.dest).unwrap().join("0");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&work).unwrap().flatten().map(|e| e.path()).collect();
    files.sort();
    assert!(files.len() > 20);
    let mut data = std::fs::read(&files[3]).unwrap();
    data[1000] ^= 0xff;
    std::fs::write(&files[3], data).unwrap();
    std::fs::remove_file(&files[7]).unwrap();
    p.limit(0);
    p.receiver.resume_job(&id).await.unwrap();
    done(&p.receiver, &id).await;
    assert_eq!(tree(&p.dest), tree(&p.shared));
    let acts = p.receiver.list_activity(100).unwrap();
    assert!(acts.iter().any(|a| a.message.contains("failed the final check")), "damage was noticed");
    p.assert_clean();
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_deletes_the_working_folder() {
    let p = Pair::new(many, false).await;
    p.limit(20);
    let id = p.start(dirs(&["set"])).await.remove(0);
    wait_for(&p.receiver, &id, "progress", |j| j.verified_bytes >= 8 << 20).await;
    p.receiver.cancel_job(&id, true).await.unwrap();
    assert_eq!(job(&p.receiver, &id).status, JobStatus::Canceled);
    assert!(tree(&p.dest).is_empty(), "nothing left: {:?}", tree(&p.dest).keys().take(3).collect::<Vec<_>>());
    // Started again, it begins from zero and finishes.
    p.limit(0);
    p.receiver.resume_job(&id).await.unwrap();
    done(&p.receiver, &id).await;
    assert_eq!(tree(&p.dest), tree(&p.shared));
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_locked_and_deleted_files_dont_stop_the_rest() {
    let p = Pair::new(
        |s| {
            many(s);
            for n in ["changed", "deleted", "locked"] {
                put(s.join(format!("set/late/{n}.bin")), noise(600_000, n.len() as u64));
            }
        },
        false,
    )
    .await;
    // Changed after the list was made, before their bytes are read. The
    // sender is held back so that this is certain.
    let mut s = p.sender.settings();
    s.upload_limit_kbps = 64;
    p.sender.update_settings(s.clone()).unwrap();
    let id = p.start(dirs(&["set"])).await.remove(0);
    p.receiver.pause_job(&id).await.unwrap();
    put(p.shared.join("set/late/changed.bin"), noise(650_000, 77));
    std::fs::remove_file(p.shared.join("set/late/deleted.bin")).unwrap();
    #[cfg(windows)]
    let lock = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(p.shared.join("set/late/locked.bin")).unwrap()
    };
    s.upload_limit_kbps = 0;
    p.sender.update_settings(s).unwrap();
    p.receiver.resume_job(&id).await.unwrap();
    done(&p.receiver, &id).await;

    let named = |n: &str| p.receiver.list_jobs().unwrap().into_iter().find(|j| j.display_name == n);
    let changed = named("changed.bin").expect("queued on its own");
    done(&p.receiver, &changed.id).await;
    let gone = named("deleted.bin").expect("queued on its own");
    let gone = wait_for(&p.receiver, &gone.id, "a clear failure", |j| j.status == JobStatus::NeedsAttention).await;
    assert!(gone.error.unwrap().contains("no longer available"));
    #[cfg(windows)]
    {
        let locked = named("locked.bin").expect("queued on its own");
        assert!(!p.dest.join("set/late/locked.bin").exists());
        drop(lock);
        done(&p.receiver, &locked.id).await;
    }
    p.receiver.remove_job(&gone.id).await.unwrap();
    // Modified dates are only kept inside packages.
    let names = |t: BTreeMap<String, Option<(String, u128)>>| t.into_iter().map(|(k, v)| (k, v.map(|v| v.0))).collect::<BTreeMap<_, _>>();
    assert_eq!(names(tree(&p.dest)), names(tree(&p.shared)), "the new version, and everything else");
    p.assert_clean();
    p.stop().await;
}
