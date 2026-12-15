//! Time a prepared distance walk or a complete Searcher request.

use std::num::NonZeroUsize;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use std::{fmt, thread};

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::{ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{DocId, Executor, Score, SegmentReader, TantivyError};

use super::*;

#[derive(clap::Args)]
pub(super) struct Args {
    #[arg(long)]
    dir: PathBuf,
    #[arg(long)]
    queries: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, value_enum)]
    path: Execution,
    /// Share distinct document lists across requests.
    #[arg(long)]
    blocks: bool,
    /// One runs on the caller. Other values select a shared pool.
    #[arg(long)]
    workers: NonZeroUsize,
    /// Concurrent Searcher requests. The direct walk takes one client.
    #[arg(long, default_value = "1")]
    clients: NonZeroUsize,
    /// Requests per client after warmup.
    #[arg(long, default_value = "7")]
    repeats: NonZeroUsize,
    #[arg(long, value_enum, default_value_t = Filter::None)]
    filter: Filter,
}

#[derive(Clone, Copy, ValueEnum)]
enum Execution {
    Direct,
    Searcher,
}

fn local_hits(
    distance: &Distance<Sphere>,
    spatial: Option<&IndexedField>,
    cache: &BlockCache,
    max_doc: u32,
    live: Option<&BitSet>,
) -> tantivy::Result<BitSet> {
    let Some(spatial) = spatial else {
        return Ok(BitSet::with_max_value(max_doc));
    };
    let cells = cache.reader(spatial)?;
    if cells.cell_count() != 0 && !cells.has_doc_ids() {
        return Err(TantivyError::InvalidArgument("missing .docids".into()));
    }
    let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
    let mut resolver = EdgeResolver::new(vec![edges]);
    Ok(distance.search(&cells, live, &mut resolver, max_doc))
}

struct Response {
    ids: Vec<u64>,
    map: Option<Duration>,
}

fn direct(
    distance: &Distance<Sphere>,
    segments: &[Segment],
    cache: &BlockCache,
    filter: Filter,
    executor: &Executor,
) -> tantivy::Result<Response> {
    let start = Instant::now();
    let hits = executor.map(
        |segment: &Segment| {
            let live = matches!(filter, Filter::Live).then_some(&segment.live);
            local_hits(
                distance,
                segment.spatial.as_ref(),
                cache,
                segment.max_doc,
                live,
            )
        },
        segments.iter(),
    )?;
    let map = start.elapsed();
    // Executor::map returns results in reader order. DocIds are local to a reader.
    let mut ids = Vec::new();
    for (segment, bits) in segments.iter().zip(hits) {
        let mut docs = BitSetDocSet::from(bits);
        while docs.doc() != TERMINATED {
            let doc = docs.doc();
            if segment.live.contains(doc) {
                ids.push(segment.source_lines[doc as usize]);
            }
            docs.advance();
        }
    }
    ids.sort_unstable();
    Ok(Response {
        ids,
        map: Some(map),
    })
}

// The application query uses a different walk. Keep this adapter local to the benchmark.
#[derive(Clone)]
struct Occupied {
    field: Field,
    cache: Arc<BlockCache>,
    set: GeometrySet<Sphere>,
    radians: f64,
    filter: Filter,
}

impl fmt::Debug for Occupied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Occupied").field(&self.radians).finish()
    }
}

impl Occupied {
    fn prepare(&self) -> Distance<Sphere> {
        Distance::new_with_walk(
            self.set.clone(),
            self.radians,
            CovererOptions::default(),
            DistanceWalk::Occupied,
        )
    }
}

impl Query for Occupied {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(Prepared {
            field: self.field,
            cache: self.cache.clone(),
            distance: self.prepare(),
            filter: self.filter,
        }))
    }
}

struct Prepared {
    field: Field,
    cache: Arc<BlockCache>,
    distance: Distance<Sphere>,
    filter: Filter,
}

impl Weight for Prepared {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let spatial = IndexedField::open(reader, self.field)?;
        let live = matches!(self.filter, Filter::Live).then(|| {
            let mut bits = BitSet::with_max_value(reader.max_doc());
            for doc in reader.doc_ids_alive() {
                bits.insert(doc);
            }
            bits
        });
        let hits = local_hits(
            &self.distance,
            spatial.as_ref(),
            &self.cache,
            reader.max_doc(),
            live.as_ref(),
        )?;
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(hits), boost)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Err(TantivyError::InvalidArgument(
            "benchmark does not score documents".into(),
        ))
    }
}

struct SourceLines(Arc<[Segment]>);

struct LocalLines {
    segments: Arc<[Segment]>,
    ordinal: usize,
    ids: Vec<u64>,
}

impl Collector for SourceLines {
    type Fruit = Vec<u64>;
    type Child = LocalLines;

    fn for_segment(&self, ordinal: u32, _: &SegmentReader) -> tantivy::Result<LocalLines> {
        Ok(LocalLines {
            segments: self.0.clone(),
            ordinal: ordinal as usize,
            ids: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, parts: Vec<Vec<u64>>) -> tantivy::Result<Vec<u64>> {
        let mut ids = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        for part in parts {
            ids.extend(part);
        }
        ids.sort_unstable();
        Ok(ids)
    }
}

impl SegmentCollector for LocalLines {
    type Fruit = Vec<u64>;

    fn collect(&mut self, doc: DocId, _: Score) {
        // Tantivy has already removed deleted documents.
        self.ids
            .push(self.segments[self.ordinal].source_lines[doc as usize]);
    }

    fn harvest(self) -> Vec<u64> {
        self.ids
    }
}

fn hosted(
    query: &Occupied,
    searcher: &Searcher,
    lines: &SourceLines,
    executor: &Executor,
) -> tantivy::Result<Response> {
    let request = || {
        searcher.search_with_executor(
            query,
            lines,
            executor,
            EnableScoring::disabled_from_searcher(searcher),
        )
    };
    // Preparation and reduction draw on the same workers as the scorers.
    let ids = match executor {
        Executor::SingleThread => request()?,
        Executor::ThreadPool(pool) => pool.install(request)?,
    };
    Ok(Response { ids, map: None })
}

fn measure(
    clients: usize,
    repeats: usize,
    expected: &[u64],
    request: impl Fn() -> tantivy::Result<Response> + Sync,
) -> Result<(Vec<u64>, Value)> {
    let ids = request()?.ids;
    if ids != expected {
        return Err("warmup disagrees with the serial walk".into());
    }
    let gate = RwLock::new(());
    let client = || -> tantivy::Result<_> {
        let mut samples = Vec::with_capacity(repeats);
        drop(gate.read().unwrap());
        let start = Instant::now();
        for _ in 0..repeats {
            let sent = Instant::now();
            let response = request()?;
            let elapsed = sent.elapsed();
            if response.ids != expected {
                return Err(TantivyError::InternalError(
                    "request disagrees with the serial walk".into(),
                ));
            }
            samples.push((elapsed, response.map));
        }
        Ok((start, Instant::now(), samples))
    };
    let batches = thread::scope(|scope| {
        // Release all callers together, even if a later spawn fails.
        let start = gate.write().unwrap();
        let handles = (0..clients)
            .map(|_| thread::Builder::new().spawn_scoped(scope, &client))
            .collect::<std::io::Result<Vec<_>>>()?;
        drop(start);
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<tantivy::Result<Vec<_>>>()
    })?;
    let first = batches.iter().map(|batch| batch.0).min().unwrap();
    let last = batches.iter().map(|batch| batch.1).max().unwrap();
    let elapsed = last.duration_since(first);
    let samples: Vec<_> = batches
        .into_iter()
        .map(|(start, end, times)| {
            let requests: Vec<_> = times
                .into_iter()
                .map(|(latency, map)| {
                    json!({
                        "latency_ns": latency.as_nanos(),
                        "map_ns": map.map(|duration| duration.as_nanos()),
                    })
                })
                .collect();
            json!({
                "start_ns": start.duration_since(first).as_nanos(),
                "end_ns": end.duration_since(first).as_nanos(),
                "requests": requests,
            })
        })
        .collect();
    Ok((
        ids,
        json!({
            "clients": samples,
            "wall_ns": elapsed.as_nanos(),
            "requests_per_second": (clients * repeats) as f64 / elapsed.as_secs_f64(),
        }),
    ))
}

pub(super) fn run(args: Args) -> Result<()> {
    let clients = args.clients.get();
    if matches!(args.path, Execution::Direct) && clients != 1 {
        return Err("the direct walk takes one client".into());
    }
    let (queries, manifest_hash) = load_queries(&args.queries)?;
    let (ingest, ingest_hash) = support::read_ingest_record(&args.dir)?;
    let meta = args.dir.join("meta.json");
    let meta_hash = file_sha256(&meta)?;
    let index = open_index(&args.dir)?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let (cache, block_report) = BlockCache::prepare(&searcher, args.blocks)?;
    let cache = Arc::new(cache);
    let lines = SourceLines(load_segments(&searcher, &ingest)?.into());
    let workers = if lines.0.len() <= 1 {
        1
    } else {
        args.workers.get()
    };
    let executor = if workers == 1 {
        Executor::single_thread()
    } else {
        Executor::multi_thread(workers, "distance-bench-")?
    };
    let pool_threads = match &executor {
        Executor::SingleThread => 0,
        Executor::ThreadPool(pool) => pool.current_num_threads(),
    };
    if workers > 1 && pool_threads != workers {
        return Err("could not create the requested number of workers".into());
    }
    fs::create_dir(&args.out)?;
    let mut results = Vec::new();
    for loaded in queries {
        let query = Occupied {
            field: searcher.schema().get_field("geometry")?,
            cache: cache.clone(),
            set: loaded.set,
            radians: loaded.radians,
            filter: args.filter,
        };
        let distance = query.prepare();
        let (expected, _) = search(
            &distance,
            &lines.0,
            false,
            args.filter,
            Walk::Occupied,
            DocIds::Sidecar,
            &BlockCache::default(),
        )?;
        let (ids, measurement) =
            measure(clients, args.repeats.get(), &expected, || match args.path {
                Execution::Direct => direct(&distance, &lines.0, &cache, args.filter, &executor),
                Execution::Searcher => hosted(&query, &searcher, &lines, &executor),
            })?;
        let file = format!("{}.ids.json", loaded.name);
        write_json(&args.out.join(&file), &ids)?;
        results.push(json!({
            "query": loaded.record,
            "hits": ids.len(),
            "result_file": file,
            "result_sha256": file_sha256(&args.out.join(&file))?,
            "measurement": measurement,
        }));
    }
    if file_sha256(&meta)? != meta_hash {
        return Err("index metadata changed during the run".into());
    }
    write_json(
        &args.out.join("run.json"),
        &json!({
            "version": 1,
            "path": match args.path { Execution::Direct => "direct", Execution::Searcher => "searcher" },
            "walk": "occupied",
            "docids": "sidecar",
            "blocks": block_report,
            "filter": args.filter.name(),
            "workers": args.workers.get(),
            "executor": if workers == 1 { "caller" } else { "pool" },
            "pool_threads": pool_threads,
            "clients": clients,
            "repeats": args.repeats.get(),
            "timing": "One warmup. Request latency includes sorting. Wall time also includes result checks.",
            "argv": std::env::args().collect::<Vec<_>>(),
            "executable": executable_record()?,
            "index_path": fs::canonicalize(&args.dir)?,
            "index_meta_sha256": meta_hash,
            "source_ingest_sha256": ingest_hash,
            "segments": support::segments(&searcher),
            "query_manifest_sha256": manifest_hash,
            "results": results,
        }),
    )
}
