//! Release measurement for the persisted matchID-shaped fixture.
#![cfg(target_os = "linux")]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{json, Value};
use surch_api::state::{AppState, DocumentWriteOperation, DocumentWriteResult};
use surch_index::mapping::IndexMapping;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const DOCS: usize = 300_000;
const INDEX: &str = "deces";
const CHILD: &str = "SURCH_TEST_REOPEN_MODE";
const DATA: &str = "SURCH_TEST_REOPEN_DATA";
const RSS: &str = "reopen_rss_anon_bytes=";

// Repeated builder fixture runs measured 4.48 MiB anonymous RSS with disk maps
// and 22.68 MiB with heap maps. The 3 MiB margin is well below the ~18 MiB gap.
const REOPEN_MARGIN_BYTES: u64 = 3 * 1024 * 1024;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn document(id: usize) -> DocumentWriteOperation {
    let uid = format!("1fef198f-825a-4c1c-9962-{id:012x}");
    let date =
        |day: usize, year: usize| format!("{year:04}{:02}{:02}", day / 28 % 12 + 1, day % 28 + 1);
    DocumentWriteOperation::Index {
        index: INDEX.into(),
        id: uid.clone(),
        source: json!({
            "UID": uid,
            "NOM": format!("nom{}", id % 20_000),
            "PRENOM": format!("prenom{}", id % 2_000),
            "DATE_NAISSANCE": date(id, 1890 + id / 336 % 110),
            "DATE_DECES": date(id, 1970 + id / 336 % 56),
            "AGE_DECES": 87.0,
            "PAYS_DECES": if id.is_multiple_of(1000) { "BELGIQUE" } else { "FRANCE" },
        }),
    }
}

fn build(root: &Path) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/matchid_compat/deces/mapping_real.json"
    ))
    .unwrap();
    let settings = fixture["settings"].clone();
    let mut mapping = IndexMapping::from_properties_value(&fixture["mappings"]["properties"])
        .expect("matchID properties");
    mapping.set_analysis(IndexMapping::from_index_settings_value(&settings).expect("analysis"));
    let app = AppState::open_with_data_dir(root).expect("open build directory");
    app.create_index(INDEX, Some(mapping), settings, Default::default());
    for start in (0..DOCS).step_by(5_000) {
        let writes = (start..start + 5_000)
            .chain(start..start + 27)
            .map(document)
            .collect();
        assert!(app
            .apply_document_writes(writes)
            .iter()
            .all(|result| matches!(result, DocumentWriteResult::Applied { .. })));
        if (start + 5_000) % 50_000 == 0 {
            app.refresh_index(INDEX).expect("seal and persist");
        }
    }
}

fn rss_anon() -> u64 {
    fs::read_to_string("/proc/self/status")
        .expect("read process memory")
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .and_then(|line| line.split_ascii_whitespace().next())
        .expect("RssAnon in KiB")
        .parse::<u64>()
        .unwrap()
        * 1024
}

fn reopen(root: &Path, disk: bool) {
    let app = AppState::open_with_data_dir(root).expect("reopen persisted index");
    let rss = rss_anon();
    assert_eq!(app.document_count(INDEX), DOCS as u64);
    assert!(app.index_segment_count(INDEX) > 1);
    assert_eq!(app.index_id_maps_on_disk(INDEX), disk);
    assert_eq!(app.index_prefix_postings_on_disk(INDEX), disk);
    let integrity = app.index_p2_integrity_metrics(INDEX).expect("P2 metrics");
    assert!(integrity.integrity_bytes > 0);
    assert_eq!(integrity.fallback_fields, 0);
    println!("{RSS}{rss}");
}

fn child(root: &Path, mode: &str) -> String {
    let disk = if mode == "disk" { "1" } else { "0" };
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "reopen_memory_budget",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD, mode)
        .env(DATA, root)
        .env("SURCH_POSTINGS_DISK", "1")
        .env("SURCH_MERGE_FANIN", "0")
        .env("SURCH_IDMAP_DISK", disk)
        .env("SURCH_PREFIX_DISK", disk)
        .env_remove("MALLOC_CONF")
        .env(
            "_RJEM_MALLOC_CONF",
            "background_thread:true,dirty_decay_ms:0,muzzy_decay_ms:0",
        )
        .output()
        .expect("run isolated test process");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{mode}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

fn measured_rss(root: &Path, mode: &str) -> u64 {
    child(root, mode)
        .lines()
        .find_map(|line| line.strip_prefix(RSS))
        .expect("reopen memory reading")
        .parse()
        .unwrap()
}

#[test]
#[ignore = "300k-document release fixture; run explicitly to calibrate reopen memory"]
fn reopen_memory_budget() {
    if let Ok(mode) = std::env::var(CHILD) {
        let root = PathBuf::from(std::env::var_os(DATA).unwrap());
        match mode.as_str() {
            "build" => build(&root),
            "disk" => reopen(&root, true),
            "heap" => reopen(&root, false),
            _ => panic!("unexpected child mode {mode}"),
        }
        return;
    }

    let temp = TempDir(std::env::temp_dir().join(format!("surch-reopen-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&temp.0).unwrap();
    child(&temp.0, "build");
    let indices: Vec<_> = fs::read_dir(temp.0.join("indices"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(indices.len(), 1);
    let mut ids_bytes = 0;
    let mut segment_bytes = 0;
    for entry in fs::read_dir(&indices[0]).unwrap() {
        let entry = entry.unwrap();
        let size = entry.metadata().unwrap().len();
        match entry
            .path()
            .extension()
            .and_then(|extension| extension.to_str())
        {
            Some("ids") => ids_bytes += size,
            Some("seg") => segment_bytes += size,
            _ => (),
        }
    }
    assert!(ids_bytes > 0 && segment_bytes > 0);
    let on_disk = measured_rss(&temp.0, "disk");
    let on_heap = measured_rss(&temp.0, "heap");
    let segment_allowance = segment_bytes + segment_bytes / 10;
    println!("reopen bytes: disk={on_disk}, heap={on_heap}, ids={ids_bytes}, segments={segment_bytes}, observed_margin={}", on_disk.saturating_sub(segment_allowance));
    assert!(on_heap.saturating_sub(on_disk) >= ids_bytes * 4 / 5);
    let margin = std::env::var("SURCH_TEST_REOPEN_MARGIN_BYTES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(REOPEN_MARGIN_BYTES);
    assert!(on_disk <= segment_allowance.saturating_add(margin));
}
