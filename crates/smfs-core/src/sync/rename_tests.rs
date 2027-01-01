//! Renaming a file and reusing its old name must keep both documents.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::api::ApiClient;
use crate::cache::db::Db;
use crate::cache::SupermemoryFs;
use crate::vfs::FileSystem;

const ROOT: u64 = 1;
const OLD: &str = "original notes";
const NEW: &str = "brand new notes";

#[derive(Clone)]
struct Doc {
    path: String,
    content: String,
    updated_at: String,
}

/// In-memory documents, keyed by ID. Processing finishes immediately.
#[derive(Default)]
struct Server {
    docs: Mutex<BTreeMap<String, Doc>>,
    /// How long a PATCH takes, to hold a rename in flight.
    patch_delay: Duration,
}

impl Server {
    async fn start(self: &Arc<Self>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().serve(stream));
            }
        });
        format!("http://{addr}")
    }

    async fn serve(self: Arc<Self>, mut stream: TcpStream) {
        let mut raw = Vec::new();
        let (head, body) = loop {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw).to_string();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let expected = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= expected {
                break (head.to_string(), body.to_string());
            }
        };
        let mut words = head.split_whitespace();
        let method = words.next().unwrap_or("").to_string();
        let target = words.next().unwrap_or("");
        let path = target.split('?').next().unwrap_or("").to_string();
        if method == "PATCH" {
            tokio::time::sleep(self.patch_delay).await;
        }
        let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let (status, reply) = self.handle(&method, &path, &body);
        let reply = reply.to_string();
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            )
            .await;
    }

    fn handle(&self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        let mut docs = self.docs.lock();
        let id = path.rsplit('/').next().unwrap_or("").to_string();
        let text = |key: &str| body[key].as_str().map(str::to_string);
        match (method, id.as_str()) {
            ("POST", "documents") => {
                let wanted = body["filepath"].as_str();
                let list: Vec<Value> = docs
                    .iter()
                    .filter(|(_, d)| {
                        wanted.is_none_or(|w| {
                            w == d.path || w.ends_with('/') && d.path.starts_with(w)
                        })
                    })
                    .map(|(id, d)| render(id, d))
                    .collect();
                let total = list.len();
                (
                    200,
                    json!({"documents": list, "pagination":
                        {"currentPage": 1, "limit": 100, "totalItems": total, "totalPages": 1}}),
                )
            }
            ("POST", "document") => {
                let id = text("id").unwrap();
                let path = text("filepath").unwrap();
                if docs.values().any(|d| d.path == path) {
                    return (409, json!({"error": "path in use"}));
                }
                let content = text("content").unwrap();
                docs.insert(
                    id.clone(),
                    Doc {
                        path,
                        content,
                        updated_at: iso_now(),
                    },
                );
                (200, json!({"id": id, "status": "queued"}))
            }
            ("PATCH", _) => {
                let wanted = text("filepath");
                if docs
                    .iter()
                    .any(|(other, d)| *other != id && Some(&d.path) == wanted.as_ref())
                {
                    return (409, json!({"error": "path in use"}));
                }
                let Some(doc) = docs.get_mut(&id) else {
                    return (404, json!({"error": "not found"}));
                };
                if let Some(path) = wanted {
                    doc.path = path;
                }
                if let Some(content) = text("content") {
                    doc.content = content;
                }
                doc.updated_at = iso_now();
                (200, json!({"id": id, "status": "queued"}))
            }
            ("DELETE", "document") => {
                let ids = body["ids"].as_array().cloned().unwrap_or_default();
                let gone = ids
                    .iter()
                    .filter(|id| docs.remove(id.as_str().unwrap()).is_some())
                    .count();
                (200, json!({"count": gone, "errors": []}))
            }
            ("GET", _) => match docs.get(&id) {
                Some(doc) => (200, render(&id, doc)),
                None => (404, json!({"error": "not found"})),
            },
            _ => (404, json!({"error": "unexpected request"})),
        }
    }

    fn files(&self) -> BTreeMap<String, String> {
        let docs = self.docs.lock();
        docs.values()
            .map(|d| (d.path.clone(), d.content.clone()))
            .collect()
    }
}

fn iso_now() -> String {
    rusqlite::Connection::open_in_memory()
        .and_then(|c| {
            c.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now')", [], |r| {
                r.get(0)
            })
        })
        .unwrap()
}

fn render(id: &str, doc: &Doc) -> Value {
    json!({"id": id, "content": doc.content, "type": "text", "metadata": {},
        "system": {"status": "done", "filepath": doc.path,
            "createdAt": doc.updated_at, "updatedAt": doc.updated_at}})
}

async fn write_new(fs: &SupermemoryFs, name: &str, content: &str) {
    let (_, file) = fs.create_file(ROOT, name, 0o644, 0, 0).await.unwrap();
    file.write(0, content.as_bytes()).await.unwrap();
    file.flush().await.unwrap();
}

async fn read(fs: &SupermemoryFs, name: &str) -> Option<String> {
    let attr = fs.lookup(ROOT, name).await.unwrap()?;
    let file = fs.open(attr.ino, 0).await.unwrap();
    let bytes = file.read(0, attr.size as usize).await.unwrap();
    Some(String::from_utf8(bytes).unwrap())
}

async fn drain(fs: &SupermemoryFs) {
    for _ in 0..200 {
        if fs.push_queue_len() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("push queue did not drain");
}

struct Mount {
    server: Arc<Server>,
    fs: Arc<SupermemoryFs>,
    stop: tokio::sync::watch::Sender<bool>,
    worker: tokio::task::JoinHandle<()>,
}

impl Mount {
    /// A mount whose `/notes.md` holds `OLD` and is fully synced.
    async fn synced(patch_delay: Duration) -> Self {
        let server = Arc::new(Server {
            patch_delay,
            ..Default::default()
        });
        let url = server.start().await;
        let db = Arc::new(Db::open_in_memory().unwrap());
        let api = Arc::new(ApiClient::new(&url, "key", "ns"));
        let fs = Arc::new(SupermemoryFs::with_api(db, api));
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(super::push::run_push_worker(fs.clone(), stopped));
        write_new(&fs, "notes.md", OLD).await;
        drain(&fs).await;
        Self {
            server,
            fs,
            stop,
            worker,
        }
    }

    /// Let everything sync, then check the server and the mount hold exactly `files`.
    async fn assert_settles_to(self, files: &[(&str, &str)]) {
        drain(&self.fs).await;
        self.fs.pull_once().await.unwrap();
        super::scan::deletion_scan(&self.fs).await.unwrap();
        let _ = self.stop.send(true);
        let _ = self.worker.await;
        let expected: BTreeMap<_, _> = files
            .iter()
            .map(|(name, text)| (format!("/{name}"), text.to_string()))
            .collect();
        let mut local = BTreeMap::new();
        for name in ["notes.md", "old.md", "older.md", "notes.md~", "tmp"] {
            if let Some(text) = read(&self.fs, name).await {
                local.insert(format!("/{name}"), text);
            }
        }
        assert_eq!((self.server.files(), local), (expected.clone(), expected));
    }
}

const BOTH: &[(&str, &str)] = &[("notes.md", NEW), ("old.md", OLD)];

#[tokio::test]
async fn name_reused_after_the_rename_was_sent() {
    let m = Mount::synced(Duration::ZERO).await;
    m.fs.rename(ROOT, "notes.md", ROOT, "old.md").await.unwrap();
    drain(&m.fs).await;
    write_new(&m.fs, "notes.md", NEW).await;
    m.assert_settles_to(BOTH).await;
}

#[tokio::test]
async fn name_reused_before_the_rename_is_sent() {
    let m = Mount::synced(Duration::ZERO).await;
    m.fs.rename(ROOT, "notes.md", ROOT, "old.md").await.unwrap();
    write_new(&m.fs, "notes.md", NEW).await;
    m.assert_settles_to(BOTH).await;
}

#[tokio::test]
async fn name_reused_while_the_rename_is_in_flight() {
    let m = Mount::synced(Duration::from_secs(2)).await;
    m.fs.rename(ROOT, "notes.md", ROOT, "old.md").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    write_new(&m.fs, "notes.md", NEW).await;
    m.assert_settles_to(BOTH).await;
}

/// The upload is still in flight when the file is renamed and its name reused.
#[tokio::test]
async fn name_reused_while_an_earlier_edit_is_in_flight() {
    let m = Mount::synced(Duration::from_secs(2)).await;
    let ino = m.fs.lookup(ROOT, "notes.md").await.unwrap().unwrap().ino;
    let file = m.fs.open(ino, 0).await.unwrap();
    file.write(0, b"ORIGINAL").await.unwrap();
    file.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(m.fs.push_queue_inspect("/notes.md").unwrap().inflight);
    m.fs.rename(ROOT, "notes.md", ROOT, "old.md").await.unwrap();
    write_new(&m.fs, "notes.md", NEW).await;
    m.assert_settles_to(&[("notes.md", NEW), ("old.md", "ORIGINAL notes")])
        .await;
}

/// Editors that save through a backup: move aside, write anew, drop the backup.
async fn backup_save(patch_delay: Duration, before_unlink: Duration) {
    let m = Mount::synced(patch_delay).await;
    m.fs.rename(ROOT, "notes.md", ROOT, "notes.md~")
        .await
        .unwrap();
    write_new(&m.fs, "notes.md", NEW).await;
    tokio::time::sleep(before_unlink).await;
    m.fs.unlink(ROOT, "notes.md~").await.unwrap();
    m.assert_settles_to(&[("notes.md", NEW)]).await;
}

#[tokio::test]
async fn backup_save_dropped_at_once() {
    backup_save(Duration::ZERO, Duration::ZERO).await;
}

#[tokio::test]
async fn backup_save_dropped_while_the_rename_is_in_flight() {
    backup_save(Duration::from_secs(2), Duration::from_millis(500)).await;
}

#[tokio::test]
async fn backup_save_dropped_after_syncing() {
    backup_save(Duration::ZERO, Duration::from_secs(2)).await;
}

/// Log rotation: the name is reused twice before anything is sent.
async fn rotate_twice(patch_delay: Duration, edit_first: bool) {
    let m = Mount::synced(patch_delay).await;
    let mut oldest = OLD;
    if edit_first {
        let ino = m.fs.lookup(ROOT, "notes.md").await.unwrap().unwrap().ino;
        let file = m.fs.open(ino, 0).await.unwrap();
        file.write(0, b"ORIGINAL").await.unwrap();
        file.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(m.fs.push_queue_inspect("/notes.md").unwrap().inflight);
        oldest = "ORIGINAL notes";
    }
    m.fs.rename(ROOT, "notes.md", ROOT, "older.md")
        .await
        .unwrap();
    write_new(&m.fs, "notes.md", "second").await;
    m.fs.rename(ROOT, "notes.md", ROOT, "old.md").await.unwrap();
    write_new(&m.fs, "notes.md", NEW).await;
    m.assert_settles_to(&[
        ("notes.md", NEW),
        ("old.md", "second"),
        ("older.md", oldest),
    ])
    .await;
}

#[tokio::test]
async fn name_reused_twice() {
    rotate_twice(Duration::ZERO, false).await;
}

#[tokio::test]
async fn name_reused_twice_while_an_edit_is_in_flight() {
    rotate_twice(Duration::from_secs(2), true).await;
}

/// The new file arrives through an atomic save instead of a direct write.
#[tokio::test]
async fn name_reused_by_an_atomic_save() {
    let m = Mount::synced(Duration::ZERO).await;
    m.fs.rename(ROOT, "notes.md", ROOT, "old.md").await.unwrap();
    write_new(&m.fs, "tmp", NEW).await;
    m.fs.rename(ROOT, "tmp", ROOT, "notes.md").await.unwrap();
    m.assert_settles_to(BOTH).await;
}

async fn write_at(fs: &SupermemoryFs, dir: u64, name: &str, content: &str) {
    let (_, file) = fs.create_file(dir, name, 0o644, 0, 0).await.unwrap();
    file.write(0, content.as_bytes()).await.unwrap();
    file.flush().await.unwrap();
}

/// Every file under the root, except the virtual profile.
async fn tree(fs: &SupermemoryFs) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![(ROOT, String::new())];
    while let Some((ino, path)) = dirs.pop() {
        for entry in fs.readdir_plus(ino).await.unwrap().unwrap() {
            let path = format!("{path}/{}", entry.name);
            if path == "/profile.md" {
                continue;
            }
            if entry.attr.is_directory() {
                dirs.push((entry.attr.ino, path));
                continue;
            }
            let file = fs.open(entry.attr.ino, 0).await.unwrap();
            let bytes = file.read(0, entry.attr.size as usize).await.unwrap();
            found.insert(path, String::from_utf8(bytes).unwrap());
        }
    }
    found
}

fn paths(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect()
}

impl Mount {
    /// `/docs/a.md` and `/docs/sub/b.md`, uploaded. `pulled` also lets a pull see them.
    async fn with_folder(pulled: bool, patch_delay: Duration) -> (Self, u64) {
        let m = Mount::synced(patch_delay).await;
        m.fs.unlink(ROOT, "notes.md").await.unwrap();
        let docs = m.fs.mkdir(ROOT, "docs", 0o755, 0, 0).await.unwrap().ino;
        let sub = m.fs.mkdir(docs, "sub", 0o755, 0, 0).await.unwrap().ino;
        write_at(&m.fs, docs, "a.md", "A").await;
        write_at(&m.fs, sub, "b.md", "B").await;
        drain(&m.fs).await;
        if pulled {
            m.fs.pull_once().await.unwrap();
        }
        (m, docs)
    }

    async fn assert_tree(self, files: &[(&str, &str)]) {
        drain(&self.fs).await;
        self.fs.pull_once().await.unwrap();
        super::scan::deletion_scan(&self.fs).await.unwrap();
        let _ = self.stop.send(true);
        let _ = self.worker.await;
        assert_eq!(
            (self.server.files(), tree(&self.fs).await),
            (paths(files), paths(files))
        );
    }
}

const MOVED: &[(&str, &str)] = &[("/archive/a.md", "A"), ("/archive/sub/b.md", "B")];

#[tokio::test]
async fn folder_renamed_after_a_pull() {
    let (m, _) = Mount::with_folder(true, Duration::ZERO).await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    m.assert_tree(MOVED).await;
}

#[tokio::test]
async fn folder_renamed_before_a_pull() {
    let (m, _) = Mount::with_folder(false, Duration::ZERO).await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    m.assert_tree(MOVED).await;
}

/// Only the file itself is renamed.
#[tokio::test]
async fn folder_file_renamed_inside_it() {
    let (m, docs) = Mount::with_folder(false, Duration::ZERO).await;
    m.fs.rename(docs, "a.md", docs, "c.md").await.unwrap();
    m.assert_tree(&[("/docs/c.md", "A"), ("/docs/sub/b.md", "B")])
        .await;
}

#[tokio::test]
async fn folder_renamed_with_an_unsent_edit() {
    let (m, docs) = Mount::with_folder(true, Duration::ZERO).await;
    let ino = m.fs.lookup(docs, "a.md").await.unwrap().unwrap().ino;
    let file = m.fs.open(ino, 0).await.unwrap();
    file.write(0, b"edited").await.unwrap();
    file.flush().await.unwrap();
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    m.assert_tree(&[("/archive/a.md", "edited"), ("/archive/sub/b.md", "B")])
        .await;
}

#[tokio::test]
async fn folder_renamed_with_an_unsent_new_file() {
    let (m, docs) = Mount::with_folder(true, Duration::ZERO).await;
    write_at(&m.fs, docs, "new.md", "N").await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    m.assert_tree(&[
        ("/archive/a.md", "A"),
        ("/archive/new.md", "N"),
        ("/archive/sub/b.md", "B"),
    ])
    .await;
}

#[tokio::test]
async fn folder_name_reused() {
    let (m, _) = Mount::with_folder(true, Duration::ZERO).await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    let docs = m.fs.mkdir(ROOT, "docs", 0o755, 0, 0).await.unwrap().ino;
    write_at(&m.fs, docs, "a.md", NEW).await;
    m.assert_tree(&[
        ("/archive/a.md", "A"),
        ("/archive/sub/b.md", "B"),
        ("/docs/a.md", NEW),
    ])
    .await;
}

#[tokio::test]
async fn folder_renamed_twice_while_the_first_is_in_flight() {
    let (m, _) = Mount::with_folder(true, Duration::from_secs(1)).await;
    m.fs.rename(ROOT, "docs", ROOT, "tmp").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    m.fs.rename(ROOT, "tmp", ROOT, "archive").await.unwrap();
    m.assert_tree(MOVED).await;
}

#[tokio::test]
async fn folder_moved_into_another_folder() {
    let (m, _) = Mount::with_folder(true, Duration::ZERO).await;
    let old = m.fs.mkdir(ROOT, "old", 0o755, 0, 0).await.unwrap().ino;
    m.fs.rename(ROOT, "docs", old, "docs").await.unwrap();
    m.assert_tree(&[("/old/docs/a.md", "A"), ("/old/docs/sub/b.md", "B")])
        .await;
}

/// A pull that lands before the renames go out must not move the files back.
#[tokio::test]
async fn folder_pulled_while_its_renames_are_in_flight() {
    let (m, _) = Mount::with_folder(false, Duration::from_secs(1)).await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    m.fs.pull_once().await.unwrap();
    m.assert_tree(MOVED).await;
}

#[tokio::test]
async fn folder_deleted_right_after_the_rename() {
    let (m, docs) = Mount::with_folder(true, Duration::ZERO).await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    m.fs.unlink(docs, "a.md").await.unwrap();
    m.assert_tree(&[("/archive/sub/b.md", "B")]).await;
}

/// More files than the worker sends at once.
#[tokio::test]
async fn folder_with_many_files() {
    let (m, docs) = Mount::with_folder(true, Duration::ZERO).await;
    for n in 0..30 {
        write_at(&m.fs, docs, &format!("{n}.md"), &format!("text {n}")).await;
    }
    drain(&m.fs).await;
    m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    drain(&m.fs).await;
    let files = m.server.files();
    assert_eq!(files.len(), 32);
    assert!(files.keys().all(|path| path.starts_with("/archive/")));
}

/// An editor can keep a file open across a rename and save it afterwards.
async fn saved_through_an_open_handle(rename_folder: bool) -> Mount {
    let (m, docs) = Mount::with_folder(true, Duration::ZERO).await;
    let ino = m.fs.lookup(docs, "a.md").await.unwrap().unwrap().ino;
    let file = m.fs.open(ino, 0).await.unwrap();
    if rename_folder {
        m.fs.rename(ROOT, "docs", ROOT, "archive").await.unwrap();
    } else {
        m.fs.rename(docs, "a.md", docs, "c.md").await.unwrap();
    }
    drain(&m.fs).await;
    file.write(0, b"saved later").await.unwrap();
    file.flush().await.unwrap();
    m
}

#[tokio::test]
async fn folder_renamed_while_a_file_is_open() {
    let m = saved_through_an_open_handle(true).await;
    m.assert_tree(&[("/archive/a.md", "saved later"), ("/archive/sub/b.md", "B")])
        .await;
}

#[tokio::test]
async fn file_renamed_while_it_is_open() {
    let m = saved_through_an_open_handle(false).await;
    m.assert_tree(&[("/docs/c.md", "saved later"), ("/docs/sub/b.md", "B")])
        .await;
}
