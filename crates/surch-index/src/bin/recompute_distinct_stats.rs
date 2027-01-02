//! Offline recompute of distinct-values field statistics (`total_terms`
//! as Σdf) for keyword fields with norms disabled, on an already
//! restored index directory.
//!
//! Segments persisted before the S3 correctif (PR #135, C.1) carry
//! occurrence-based `total_terms` in their `.seg` files; reopening an
//! index reads those counters verbatim, so restoring alone does not fix
//! BM25 `avgdl`. This tool recomputes `total_terms` per segment from the
//! live postings (Σdf, tombstoned documents excluded) and persists the
//! corrected segment files — `doc_count` is preserved (see
//! `recompute_distinct_field_stats` in `document_index::persist`).
//!
//! Usage:
//!   recompute_distinct_stats <index-dir> <field>... --mapping <mapping.json> [--dry-run]
//!
//! `<field>...` are the explicit target fields (e.g.
//! `COMMUNE_NAISSANCE.raw COMMUNE_DECES.raw`); each must resolve in the
//! mapping to a keyword field with norms disabled, otherwise the run
//! refuses before writing anything. `--mapping` takes the index mapping
//! JSON (the `properties` object, or a full `{"mappings": {"properties":
//! …}}` document); segment files carry no mapping, so the guard cannot
//! be evaluated without it. `--dry-run` prints the report and writes
//! nothing.
//!
//! Directory modes: when `<index-dir>/MANIFEST` exists it is authoritative
//! (its segment descriptors drive the recompute and its rewrite, with
//! the corrected descriptors, commits the run — a failure before that
//! rewrite leaves the committed index untouched). Without a `MANIFEST`
//! the tool scans `seg-<id>.seg` files and prints the updated
//! descriptors for the caller to commit itself. The manifest wire
//! format is `pub(crate)` in `surch-api`, so it is replicated here
//! field-for-field and pinned to kind/version 1: `FramedReader::open`
//! rejects any other version, making a format bump fail closed instead
//! of corrupting the manifest.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use surch_index::document_index::{
    recompute_distinct_field_stats, DistinctStatsReport, PersistedSegment,
};
use surch_index::mapping::IndexMapping;
use surch_store::persist::{
    atomic_replace_framed, hash_file_range, FramedReader, PersistedFile, FRAME_HEADER_LEN,
};

const MANIFEST_NAME: &str = "MANIFEST";
const MANIFEST_KIND: [u8; 4] = *b"MANI";
const MANIFEST_VERSION: u32 = 1;

const USAGE: &str = "usage: recompute_distinct_stats <index-dir> <field>... \
    --mapping <mapping.json> [--dry-run]";

enum CliError {
    Usage(String),
    Run(Box<dyn std::error::Error>),
}

impl From<std::io::Error> for CliError {
    fn from(error: std::io::Error) -> Self {
        CliError::Run(Box::new(error))
    }
}

impl From<surch_store::persist::PersistError> for CliError {
    fn from(error: surch_store::persist::PersistError) -> Self {
        CliError::Run(Box::new(error))
    }
}

impl From<surch_index::document_index::DistinctStatsError> for CliError {
    fn from(error: surch_index::document_index::DistinctStatsError) -> Self {
        CliError::Run(Box::new(error))
    }
}

impl From<serde_json::Error> for CliError {
    fn from(error: serde_json::Error) -> Self {
        CliError::Run(Box::new(error))
    }
}

impl From<surch_index::mapping::MappingError> for CliError {
    fn from(error: surch_index::mapping::MappingError) -> Self {
        CliError::Run(Box::new(error))
    }
}

/// Field-for-field replica of `surch-api`'s `IndexManifest` wire layout
/// (see the module doc on why this exists and how it fails closed).
struct ManifestReplica {
    name: String,
    generation: u64,
    next_file_id: u64,
    meta: PersistedFile,
    ids: PersistedFile,
    segments: Vec<PersistedSegment>,
    source_len: u64,
    source_chunks: Vec<(u64, [u8; 32])>,
}

impl ManifestReplica {
    fn read(dir: &Path) -> Result<Self, CliError> {
        let mut input =
            FramedReader::open(&dir.join(MANIFEST_NAME), MANIFEST_KIND, MANIFEST_VERSION)?;
        let name = input.get_str()?;
        let generation = input.get_u64()?;
        let next_file_id = input.get_u64()?;
        let meta = PersistedFile::decode(&mut input)?;
        let ids = PersistedFile::decode(&mut input)?;
        let count = input.get_count(8)?;
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            segments.push(PersistedSegment::decode(&mut input)?);
        }
        let source_len = input.get_u64()?;
        let chunk_count = input.get_count(40)?;
        let mut source_chunks = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            let end = input.get_u64()?;
            let mut hash = [0u8; 32];
            input.get_raw(&mut hash)?;
            source_chunks.push((end, hash));
        }
        input.finish()?;
        Ok(Self {
            name,
            generation,
            next_file_id,
            meta,
            ids,
            segments,
            source_len,
            source_chunks,
        })
    }

    fn write(&self, dir: &Path) -> Result<(), CliError> {
        atomic_replace_framed(dir, MANIFEST_NAME, MANIFEST_KIND, MANIFEST_VERSION, |out| {
            out.put_str(&self.name)?;
            out.put_u64(self.generation)?;
            out.put_u64(self.next_file_id)?;
            self.meta.encode(out)?;
            self.ids.encode(out)?;
            out.put_u64(self.segments.len() as u64)?;
            for segment in &self.segments {
                segment.encode(out)?;
            }
            out.put_u64(self.source_len)?;
            out.put_u64(self.source_chunks.len() as u64)?;
            for (end, hash) in &self.source_chunks {
                out.put_u64(*end)?;
                out.put_raw(hash)?;
            }
            Ok(())
        })?;
        Ok(())
    }
}

/// `seg-<id>.seg` scan for directories without a `MANIFEST`: descriptors
/// are synthesized from the files themselves (payload hash for the
/// framed `.seg`, whole-file hash for `.pst`/`.sub`, exactly as the
/// writers recorded them).
fn scan_segments(dir: &Path) -> Result<(Vec<PersistedSegment>, u64), CliError> {
    let mut found: Vec<(u64, String)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".seg") else {
            continue;
        };
        let Some(id) = stem
            .strip_prefix("seg-")
            .and_then(|digits| digits.parse::<u64>().ok())
        else {
            continue;
        };
        found.push((id, name));
    }
    found.sort_by_key(|(id, _)| *id);
    let mut next_file_id = 0u64;
    let mut segments = Vec::with_capacity(found.len());
    for (id, meta_name) in found {
        next_file_id = next_file_id.max(id + 1);
        let meta_path = dir.join(&meta_name);
        let len = std::fs::metadata(&meta_path)?.len();
        let hash = hash_file_range(&meta_path, FRAME_HEADER_LEN, len)?;
        let stem = meta_name.trim_end_matches(".seg");
        let data_file = |suffix: &str| -> Result<Option<PersistedFile>, CliError> {
            let name = format!("{stem}{suffix}");
            if dir.join(&name).exists() {
                Ok(Some(PersistedFile::describe(dir, &name)?))
            } else {
                Ok(None)
            }
        };
        segments.push(PersistedSegment {
            meta: PersistedFile {
                name: meta_name,
                len,
                hash,
            },
            postings: data_file(".pst")?,
            subfields: data_file(".sub")?,
        });
    }
    Ok((segments, next_file_id))
}

fn load_mapping(path: &Path) -> Result<IndexMapping, CliError> {
    let text = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&text)?;
    let properties = value
        .get("properties")
        .or_else(|| value.get("mappings").and_then(|m| m.get("properties")))
        .unwrap_or(&value);
    Ok(IndexMapping::from_properties_value(properties)?)
}

struct Args {
    dir: PathBuf,
    fields: Vec<String>,
    mapping: PathBuf,
    dry_run: bool,
}

fn parse_args(argv: &[String]) -> Result<Args, CliError> {
    let mut dry_run = false;
    let mut mapping: Option<PathBuf> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--mapping" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CliError::Usage("--mapping needs a path".to_owned()))?;
                mapping = Some(PathBuf::from(value));
            }
            _ if arg.starts_with("--mapping=") => {
                mapping = Some(PathBuf::from(&arg["--mapping=".len()..]));
            }
            _ if arg.starts_with("--") => {
                return Err(CliError::Usage(format!("unknown option {arg:?}")));
            }
            _ => positionals.push(arg.clone()),
        }
    }
    let mut positionals = positionals.into_iter();
    let dir = positionals
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| CliError::Usage(format!("{USAGE}\nmissing <index-dir>")))?;
    let fields: Vec<String> = positionals.collect();
    if fields.is_empty() {
        return Err(CliError::Usage(format!(
            "{USAGE}\nmissing at least one <field>"
        )));
    }
    let mapping = mapping.ok_or_else(|| {
        CliError::Usage(format!(
            "{USAGE}\n--mapping <mapping.json> is required: segment files carry \
             no mapping, so the keyword/no-norms guard cannot be evaluated without it"
        ))
    })?;
    Ok(Args {
        dir,
        fields,
        mapping,
        dry_run,
    })
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn print_report(
    dir: &Path,
    manifest_mode: bool,
    original: &[PersistedSegment],
    updated: &[PersistedSegment],
    report: &DistinctStatsReport,
) {
    println!(
        "recompute_distinct_stats dir={} mode={} dry_run={}",
        dir.display(),
        if manifest_mode { "manifest" } else { "scan" },
        report.dry_run
    );
    let mut rewritten = 0usize;
    let mut would_rewrite = 0usize;
    for field in &report.fields {
        println!(
            "field={} doc_count={} (unchanged) total_terms {} -> {} distinct_terms_scanned={}",
            field.field,
            field.doc_count,
            field.old_total_terms,
            field.new_total_terms,
            field.distinct_terms_scanned
        );
        for segment in &field.segments {
            if segment.rewritten {
                rewritten += 1;
            }
            if segment.old_total_terms != segment.new_total_terms {
                would_rewrite += 1;
            }
            println!(
                "  segment={} total_terms {} -> {} doc_count={} distinct_terms={} rewritten={}",
                segment.segment_file,
                segment.old_total_terms,
                segment.new_total_terms,
                segment.doc_count,
                segment.distinct_terms,
                segment.rewritten
            );
        }
    }
    if report.dry_run {
        println!("dry-run: {would_rewrite} segment(s) would be rewritten, nothing written");
    } else if manifest_mode {
        if updated != original {
            println!("manifest updated: MANIFEST rewritten with the new segment descriptors");
        } else {
            println!("manifest unchanged: no segment needed a rewrite");
        }
    } else if updated != original {
        println!("updated segment descriptors (no MANIFEST present; commit them yourself):");
        for (before, after) in original.iter().zip(updated) {
            if before != after {
                println!(
                    "  {} name={} len={} hash={}",
                    before.meta.name,
                    after.meta.name,
                    after.meta.len,
                    hex(&after.meta.hash)
                );
            }
        }
    }
    println!(
        "done fields={} segments_rewritten={}",
        report.fields.len(),
        rewritten
    );
}

fn run() -> Result<(), CliError> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = parse_args(&argv)?;
    if !args.dir.is_dir() {
        return Err(CliError::Run(
            format!(
                "index directory {:?} does not exist or is not a directory",
                args.dir
            )
            .into(),
        ));
    }
    let mapping = load_mapping(&args.mapping)?;
    let manifest_mode = args.dir.join(MANIFEST_NAME).exists();
    let (original, mut next_file_id, mut manifest) = if manifest_mode {
        let manifest = ManifestReplica::read(&args.dir)?;
        let next_file_id = manifest.next_file_id;
        let segments = manifest.segments.clone();
        (segments, next_file_id, Some(manifest))
    } else {
        let (segments, next_file_id) = scan_segments(&args.dir)?;
        (segments, next_file_id, None)
    };
    let (updated, report) = recompute_distinct_field_stats(
        &args.dir,
        &original,
        &mapping,
        &args.fields,
        &mut next_file_id,
        args.dry_run,
    )?;
    if !args.dry_run && updated != original {
        if let Some(manifest) = manifest.as_mut() {
            manifest.segments = updated.clone();
            manifest.next_file_id = next_file_id;
            manifest.write(&args.dir)?;
        }
    }
    print_report(&args.dir, manifest_mode, &original, &updated, &report);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Usage(message)) => {
            eprintln!("recompute_distinct_stats: {message}");
            ExitCode::from(2)
        }
        Err(CliError::Run(error)) => {
            eprintln!("recompute_distinct_stats: {error}");
            ExitCode::FAILURE
        }
    }
}
