// Merge segments in an index directory. Segments are merged in groups, repeating
// until the target segment count is reached.

#[path = "merge/profile.rs"]
pub(crate) mod profile;
#[path = "named_places/protocol.rs"]
mod protocol;
#[path = "merge/seal.rs"]
mod seal;

use std::path::Path;
use std::time::Instant;

use clap::Parser;
use riffle::open_index;
use tantivy::index::SegmentId;
use tantivy::indexer::NoMergePolicy;
use tantivy::IndexWriter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[cfg(test)]
fn interrupt(at: &str) {
    if std::env::var("RIFFLE_TEST_MERGE_STOP").as_deref() == Ok(at) {
        std::process::exit(86);
    }
}

#[derive(Parser)]
#[command(about = "Merge segments in a tantivy index directory")]
pub(crate) struct Args {
    /// Path to an existing index directory.
    #[arg(long)]
    dir: String,

    /// Stop merging when this many segments remain.
    #[arg(long, default_value_t = 1)]
    target: usize,

    /// Number of segments to merge at once.
    #[arg(long, default_value_t = 2)]
    segments: usize,

    /// Limit rounds in this invocation. Zero prepares a tagged build without merging.
    #[arg(long)]
    rounds: Option<usize>,

    /// Number of indexing threads.
    #[arg(long, default_value_t = 1)]
    threads: usize,
}

fn main() -> Result<()> {
    let search = std::env::current_exe()?
        .with_file_name(format!("named-places{}", std::env::consts::EXE_SUFFIX));
    run(Args::parse(), &search)
}

pub(crate) fn run(args: Args, search: &Path) -> Result<()> {
    if args.target == 0
        || args.segments < 2
        || args.threads == 0
        || args.threads > usize::MAX / 15_000_000
    {
        return Err(
            "require a positive target, at least two segments per merge and positive threads"
                .into(),
        );
    }
    let index = open_index(&args.dir)?;
    let meta = index.load_metas()?;
    // Only the generic no-op can return without checking a generation under lock.
    if meta.segments.len() <= args.target && !meta.payload.as_deref().is_some_and(protocol::tagged)
    {
        eprintln!("{} segments", meta.segments.len());
        return Ok(());
    }
    drop(meta);
    let mut writer: IndexWriter =
        index.writer_with_num_threads(args.threads, args.threads * 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let meta = index.load_metas()?;
    let seal = protocol::require_complete(args.dir.as_ref(), meta.payload.as_deref())?
        .map(|state| {
            if !index.validate_checksum()?.is_empty() {
                return Err("damaged committed index files".into());
            }
            seal::Seal::open(&args, &meta, state, &mut writer, search)
        })
        .transpose()?;
    drop(meta);
    let mut rounds = 0;
    loop {
        let meta = index.load_metas()?;
        let layout = seal.as_ref().map(|s| s.layout(&meta)).transpose()?;
        let segment_ids: Vec<SegmentId> = meta.segments.iter().map(|s| s.id()).collect();
        drop(meta);
        let n = segment_ids.len();
        eprintln!("{} segments", n);
        if n <= args.target {
            if let Some(seal) = &seal {
                seal.finish(&index, args.target)?;
            }
            break;
        }
        if args.rounds == Some(rounds) {
            break;
        }
        if rounds == 0 && seal.is_some() {
            writer.garbage_collect_files().wait()?;
        }
        let start = Instant::now();
        let mut i = 0;
        let mut merges = Vec::new();
        while i < n {
            let remaining = n - i;
            let group_size = if remaining - 1 == args.segments {
                remaining
            } else {
                std::cmp::min(args.segments, remaining)
            };
            if group_size < 2 {
                break;
            }
            let group: Vec<SegmentId> = segment_ids[i..i + group_size].to_vec();
            eprintln!("merging {} segments: {:?}", group.len(), group);
            let merge = writer.merge(&group);
            if seal.is_some() {
                // Publish one group at a time. No plain commit: it would erase the seal.
                let merged = merge.wait()?.ok_or("tagged merge lost all documents")?;
                eprintln!("  -> {}", merged.id().uuid_string());
                #[cfg(test)]
                interrupt("after-group");
            } else {
                merges.push(merge);
            }
            i += group_size;
        }

        for merge in merges {
            match merge.wait()? {
                Some(meta) => eprintln!("  -> {}", meta.id().uuid_string()),
                None => eprintln!("  -> no output"),
            }
        }

        if let (Some(seal), Some(input)) = (&seal, layout) {
            seal.record_round(start, &input, n, &index.load_metas()?)?;
        }
        rounds += 1;
    }
    writer.wait_merging_threads()?;
    Ok(())
}
