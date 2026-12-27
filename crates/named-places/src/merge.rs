// Merge segments in an index directory. Segments are merged in groups, repeating
// until the target segment count is reached.

// Select the same exact declaration as search, without rendering its stored fields.
#[allow(dead_code)]
#[path = "named_places/declaration.rs"]
pub(crate) mod declaration;
#[path = "merge/profile.rs"]
pub(crate) mod profile;
#[path = "named_places/protocol.rs"]
mod protocol;
#[path = "merge/seal.rs"]
mod seal;

use std::path::Path;
use std::time::Instant;

use clap::Parser;
use riffle::consumer::{inspect, Maintenance};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[cfg(test)]
fn interrupt(at: &str) {
    if std::env::var("RIFFLE_TEST_MERGE_STOP").as_deref() == Ok(at) {
        std::process::exit(86);
    }
}

#[derive(Parser)]
#[command(about = "Merge segments in a Riffle index directory")]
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
    let inspection = inspect(&args.dir)?;
    // Only the generic no-op may use the unlocked inventory.
    if inspection.segment_count() <= args.target
        && !inspection.payload().is_some_and(protocol::tagged)
    {
        eprintln!("{} segments", inspection.segment_count());
        return Ok(());
    }
    drop(inspection);
    let mut writer = Maintenance::open(&args.dir, args.threads)?;
    let meta = writer.generation()?;
    let seal = protocol::require_complete(args.dir.as_ref(), meta.payload.as_deref())?
        .map(|checkpoint| {
            // Never admit a tagged layout from the unlocked preflight.
            let locked = inspect(&args.dir)?;
            if locked.payload() != meta.payload.as_deref() {
                return Err("checkpoint changed under maintenance lock".into());
            }
            protocol::select(&locked, Some(&checkpoint))?;
            drop(locked);
            if !writer.damaged_files()?.is_empty() {
                return Err("damaged committed index files".into());
            }
            seal::Seal::open(&args, &meta, checkpoint, &mut writer, search)
        })
        .transpose()?;
    drop(meta);
    let mut rounds = 0;
    loop {
        let meta = writer.generation()?;
        let layout = seal.as_ref().map(|s| s.layout(&meta)).transpose()?;
        let n = meta.segments.len();
        eprintln!("{} segments", n);
        if n <= args.target {
            if let Some(seal) = &seal {
                seal.finish(&writer, args.target)?;
            }
            break;
        }
        if args.rounds == Some(rounds) {
            break;
        }
        if rounds == 0 && seal.is_some() {
            writer.collect_garbage()?;
        }
        let start = Instant::now();
        let mut i = 0;
        let mut groups = Vec::new();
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
            let group = &meta.segments[i..i + group_size];
            eprintln!("merging {} segments: {:?}", group.len(), group);
            if seal.is_some() {
                // Publish one group at a time, handing control back between groups.
                let merged = writer
                    .submit(&[group])?
                    .next()
                    .unwrap()?
                    .ok_or("tagged merge lost all documents")?;
                eprintln!("  -> {merged}");
                #[cfg(test)]
                interrupt("after-group");
            } else {
                groups.push(group);
            }
            i += group_size;
        }

        if seal.is_none() {
            for result in writer.submit(&groups)? {
                match result? {
                    Some(id) => eprintln!("  -> {id}"),
                    None => eprintln!("  -> no output"),
                }
            }
        }

        if let (Some(seal), Some(input)) = (&seal, layout) {
            seal.record_round(start, &input, n, &writer.generation()?)?;
        }
        rounds += 1;
    }
    writer.finish()?;
    Ok(())
}
