//! What the server does with few file descriptors, or none: an idle index
//! holds one, and a refused one loses nothing that was acknowledged.
//!
//! The limit is the one of a process, so each test runs in a process of its
//! own, started with a low `ulimit -n`.
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::{app_router_with_state, state::AppState, AppRouterState};
use tower::ServiceExt;

const ROOT: &str = "SURCH_TEST_FD_ROOT";

/// Run `test` of this file again, alone in a process that may open `limit`
/// files, with the settings of production for what is kept on disk.
fn alone(test: &str, limit: u32) {
    let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("surch-{test}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(root.join("spill")).unwrap();
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("ulimit -n {limit} && exec \"$0\" \"$@\""))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(ROOT, &root)
        .env("TMPDIR", root.join("spill"))
        .env("SURCH_POSTINGS_DISK", "1")
        .env("SURCH_PREFIX_DISK", "1")
        .env("SURCH_IDMAP_DISK", "1")
        .env("SURCH_SOURCE_COMPRESS", "1")
        .env("SURCH_MERGE_FANIN", "3")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    let passed = output.status.success() && text.contains("1 passed");
    assert!(passed, "{text}\n{errors}");
    print!("{text}");
}

fn child_root() -> Option<PathBuf> {
    std::env::var_os(ROOT).map(PathBuf::from)
}

fn open_files() -> usize {
    let entries = std::fs::read_dir("/proc/self/fd").expect("/proc/self/fd");
    // The listing has one open too.
    entries.count() - 1
}

/// Every file descriptor the process has left.
struct Hoard(#[allow(dead_code)] Vec<File>);

impl Hoard {
    /// Take them all, then give `left` back.
    fn leaving(left: usize) -> Self {
        let mut files = Vec::new();
        let error = loop {
            match File::open("/dev/null") {
                Ok(file) => files.push(file),
                Err(error) => break error,
            }
        };
        assert_eq!(error.raw_os_error(), Some(24), "{error}");
        files.truncate(files.len().checked_sub(left).expect("free descriptors"));
        Self(files)
    }
}

struct Server {
    router: Router,
    app: AppState,
}

impl Server {
    fn open(root: &Path) -> Self {
        let app = AppState::open_with_data_dir(root).expect("the data directory opens");
        let router = app_router_with_state(AppRouterState {
            app: app.clone(),
            ..Default::default()
        });
        Self { router, app }
    }

    async fn call(&self, method: Method, path: &str, body: String) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn try_call(&self, method: Method, path: &str, body: Value) -> bool {
        let body = match body {
            Value::Null => String::new(),
            body => body.to_string(),
        };
        self.call(method, path, body).await.0.is_success()
    }

    async fn call_ok(&self, method: Method, path: &str, body: Value) {
        assert!(self.try_call(method, path, body).await, "{path}");
    }

    /// Write documents, and return the ones that were acknowledged.
    async fn bulk(&self, index: &str, ids: impl Iterator<Item = u32>) -> BTreeSet<u32> {
        let ids: Vec<u32> = ids.collect();
        let mut lines = String::new();
        for id in &ids {
            lines += &json!({"index": {"_index": index, "_id": id.to_string()}}).to_string();
            lines += "\n";
            lines += &document(*id).to_string();
            lines += "\n";
        }
        let (status, answer) = self.call(Method::POST, "/_bulk", lines).await;
        if !status.is_success() {
            return BTreeSet::new();
        }
        let items = answer["items"].as_array().expect("items");
        assert_eq!(items.len(), ids.len());
        let written = |item: &Value| item["index"]["status"].as_u64().unwrap() < 300;
        let acknowledged = ids.iter().zip(items).filter(|(_, item)| written(item));
        acknowledged.map(|(id, _)| *id).collect()
    }

    /// The index holds exactly `ids`, and finds each by a word only it has.
    async fn check(&self, when: &str, index: &str, ids: &BTreeSet<u32>) {
        assert_eq!(self.app.count(index), ids.len() as u64, "{when}: {index}");
        let step = (ids.len() / 25).max(1);
        for id in ids.iter().step_by(step) {
            let query = json!({"query": {"match": {"word": format!("w{id}x")}}});
            let path = format!("/{index}/_search");
            let (status, found) = self.call(Method::POST, &path, query.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{when}: {index}: {found}");
            let hits = found["hits"]["hits"].as_array().expect("hits");
            assert_eq!(hits.len(), 1, "{when}: document {id} of {index}: {found}");
            assert_eq!(hits[0]["_source"], document(*id), "{when}: {index}");
        }
        let mut query = json!({"size": 0, "track_total_hits": true,
            "query": {"term": {"tag": "all"}}});
        // Without a mapping `tag` is a text, which has no such aggregation.
        if !index.starts_with("implicit") {
            query["aggs"] = json!({"tags": {"terms": {"field": "tag"}}});
        }
        let path = format!("/{index}/_search");
        let (status, found) = self.call(Method::POST, &path, query.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{when}: {index}: {found}");
        let total = found["hits"]["total"]["value"].as_u64();
        assert_eq!(total, Some(ids.len() as u64), "{when}: {index}: {found}");
    }
}

fn document(id: u32) -> Value {
    let words: Vec<String> = (0..12u32)
        .map(|n| format!("{:x}", (id * 31 + n).wrapping_mul(0x9E37_79B1)))
        .collect();
    json!({"word": format!("w{id}x {}", words.join(" ")), "tag": "all"})
}

fn mapping() -> Value {
    json!({"mappings": {"properties": {
        "word": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "tag": {"type": "keyword"}
    }}})
}

/// What a crash now would leave.
fn crash_image(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    copy_tree(from, to);
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        match entry.file_type().unwrap().is_dir() {
            true => copy_tree(&entry.path(), &target),
            false => drop(std::fs::copy(entry.path(), target).unwrap()),
        }
    }
}

#[test]
fn an_idle_index_holds_one_file() {
    let Some(root) = child_root() else {
        return alone("an_idle_index_holds_one_file", 160);
    };
    const INDICES: usize = 100;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let ids = |n: usize| (0..20 + n as u32 % 7).collect::<BTreeSet<u32>>();
        let data = root.join("data");
        let server = Server::open(&data);
        for n in 0..INDICES {
            let index = format!("i{n}");
            server
                .call_ok(Method::PUT, &format!("/{index}"), mapping())
                .await;
            for batch in 0..2 {
                let part = ids(n).into_iter().filter(|id| id % 2 == batch);
                let expected = ids(n).into_iter().filter(|id| id % 2 == batch).count();
                assert_eq!(server.bulk(&index, part).await.len(), expected);
                let refresh = format!("/{index}/_refresh");
                server.call_ok(Method::POST, &refresh, Value::Null).await;
            }
        }
        let open = open_files();
        println!("{INDICES} indices, {open} open files");
        assert!(open <= INDICES + 25, "{open} open files");
        for n in 0..INDICES {
            server.check("written", &format!("i{n}"), &ids(n)).await;
        }
        drop(server);

        let server = Server::open(&data);
        let open = open_files();
        println!("{INDICES} indices reopened, {open} open files");
        assert!(open <= INDICES + 25, "{open} open files");
        for n in 0..INDICES {
            server.check("reopened", &format!("i{n}"), &ids(n)).await;
        }
    });
}

/// Every operation runs with 0, 1, 2… file descriptors left. Whatever is
/// acknowledged is searchable at once, in a crash image once it is committed,
/// and after a restart. What fails changes nothing, and works again as soon as
/// there are file descriptors.
#[test]
fn nothing_is_lost_without_file_descriptors() {
    let Some(root) = child_root() else {
        return alone("nothing_is_lost_without_file_descriptors", 128);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let data = root.join("data");
        let server = Server::open(&data);
        // Acknowledged documents of the indices that exist.
        let mut kept: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for index in ["small", "large"] {
            let path = format!("/{index}");
            server.call_ok(Method::PUT, &path, mapping()).await;
            kept.insert(index.into(), server.bulk(index, 0..40).await);
            assert_eq!(kept[index].len(), 40);
        }
        for index in ["small", "large"] {
            let path = format!("/{index}/_refresh");
            server.call_ok(Method::POST, &path, Value::Null).await;
        }
        let mut aliases: BTreeSet<String> = BTreeSet::new();
        let mut outcomes: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
        let mut count = |what: &'static str, done: bool| {
            let (ok, refused) = outcomes.entry(what).or_default();
            *if done { ok } else { refused } += 1;
        };

        for round in 0..14u32 {
            let left = round as usize;
            // Made and committed with every descriptor at hand.
            let doomed = format!("doomed{round}");
            server
                .call_ok(Method::PUT, &format!("/{doomed}"), mapping())
                .await;
            let written = server.bulk(&doomed, 0..5).await;
            assert_eq!(written.len(), 5);
            kept.insert(doomed.clone(), written);

            let hoard = Hoard::leaving(left);
            let start = 1_000 * (round + 1);
            let small = server.bulk("small", start..start + 20).await;
            // Its files are open: nothing to refuse.
            assert_eq!(small.len(), 20, "round {round}");
            kept.get_mut("small").unwrap().extend(small);
            if round % 4 == 0 {
                let large = server.bulk("large", start..start + 4_000).await;
                kept.get_mut("large").unwrap().extend(large);
            }
            let mut committed = Vec::new();
            for index in ["small", "large"] {
                let path = format!("/{index}/_refresh");
                let done = server.try_call(Method::POST, &path, Value::Null).await;
                count("commit", done);
                if done {
                    committed.push((index, kept[index].clone()));
                }
            }
            for index in ["small", "large"] {
                server
                    .check(&format!("round {round}"), index, &kept[index])
                    .await;
            }
            // An index made by its first write.
            let implicit = format!("implicit{round}");
            let written = server.bulk(&implicit, 0..5).await;
            count("first write", !written.is_empty());
            // An index made by a request.
            let made = format!("made{round}");
            let path = format!("/{made}");
            let done = server.try_call(Method::PUT, &path, mapping()).await;
            count("create", done);
            assert_eq!(server.app.index_exists(&made), done, "round {round}");
            let settings = json!({"index": {"refresh_interval": "30s"}});
            let path = "/small/_settings";
            count(
                "settings",
                server.try_call(Method::PUT, path, settings).await,
            );
            let alias = format!("alias{round}");
            let action = json!({"actions": [{"add": {"index": "small", "alias": alias}}]});
            let aliased = server.try_call(Method::POST, "/_aliases", action).await;
            count("alias", aliased);
            let path = format!("/{doomed}");
            let deleted = server.try_call(Method::DELETE, &path, Value::Null).await;
            count("delete", deleted);
            assert_eq!(server.app.index_exists(&doomed), !deleted, "round {round}");
            drop(hoard);

            if done {
                kept.insert(made.clone(), BTreeSet::new());
            }
            if aliased {
                aliases.insert(alias);
            }
            if deleted {
                kept.remove(&doomed);
            }
            // A crash now finds what was reported as committed.
            let image = root.join("image");
            crash_image(&data, &image);
            let crashed = Server::open(&image);
            assert_eq!(crashed.app.index_exists(&made), done, "round {round}");
            assert_eq!(crashed.app.index_exists(&doomed), !deleted, "round {round}");
            for alias in &aliases {
                let path = format!("/{alias}/_count");
                crashed.call_ok(Method::GET, &path, Value::Null).await;
            }
            for (index, ids) in &committed {
                crashed.check("crashed", index, ids).await;
            }
            drop(crashed);
            // Nothing stays refused. A failed merge is tried again after a
            // delay, and its index commits then.
            let again = server.bulk(&implicit, 0..5).await;
            assert_eq!(again.len(), 5, "round {round}");
            kept.insert(implicit.clone(), again);
            let touched = ["small", "large", &implicit, &doomed];
            for index in touched
                .into_iter()
                .filter(|&index| kept.contains_key(index))
            {
                let path = format!("/{index}/_refresh");
                let deadline = Instant::now() + Duration::from_secs(90);
                loop {
                    let (status, answer) = server.call(Method::POST, &path, String::new()).await;
                    if status.is_success() {
                        break;
                    }
                    let merge = answer.to_string().contains("segment merge aborted");
                    let wait = merge && Instant::now() < deadline;
                    assert!(wait, "round {round}: {index}: {answer}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        println!("done, refused: {outcomes:?}");
        // The low rounds refuse, the high ones do not.
        for (what, (done, refused)) in &outcomes {
            assert!(*done > 0 && *refused > 0, "{what}: {outcomes:?}");
        }
        for (index, ids) in &kept {
            server.check("written", index, ids).await;
        }
        drop(server);
        let server = Server::open(&data);
        let found: BTreeSet<String> = server.app.index_names().into_iter().collect();
        assert_eq!(found, kept.keys().cloned().collect());
        for (index, ids) in &kept {
            server.check("reopened", index, ids).await;
        }
    });
}
