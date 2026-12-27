//! Evidence belongs to an index generation. A round is an observation, never a cursor.
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use riffle::consumer::{Generation, Maintenance};
use serde_json::{json, Value};
use tempfile::NamedTempFile;

use super::profile::Profile;
use super::protocol::{self, digest};
use super::{Args, Result};

const BEFORE: &str = "pre-merge.json";
const ENDPOINT: &str = "merge-complete.json";

fn sha(value: &Value) -> Result<String> {
    Ok(digest(&serde_json::to_vec(value)?))
}

fn file_sha(path: &Path) -> Result<String> {
    let mut input = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = sha2::Sha256::default();
    std::io::copy(&mut input, &mut hasher)?;
    Ok(format!("{:x}", sha2::Digest::finalize(hasher)))
}

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.try_exists()? {
        if fs::read(path)? != bytes {
            return Err(format!("conflicting evidence: {}", path.display()).into());
        }
        return Ok(());
    }
    let dir = path.parent().ok_or("missing evidence directory")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

// Match the sorted inventory frozen at EOF, not a count of batches or an opstamp.
fn inventory(meta: &Generation, documents: u64) -> Result<Value> {
    let mut rows = Vec::new();
    let mut live = 0;
    for segment in &meta.segments {
        if segment.deleted_docs != 0 {
            return Err("cannot compact a tagged build with deletes".into());
        }
        live += u64::from(segment.max_doc);
        rows.push(json!({
            "id": segment.id, "max_doc":segment.max_doc,
            "live_docs":segment.live_docs, "deleted_docs":segment.deleted_docs,
        }));
    }
    if live != documents {
        return Err("committed population changed during compaction".into());
    }
    rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(Value::Array(rows))
}

pub(super) struct Seal {
    payload: String,
    dir: PathBuf,
    search: PathBuf,
    profile: Profile,
    dataset: String,
    documents: u64,
    baseline: Value,
    before_sha: String,
    parameters: Value,
}

impl Seal {
    pub(super) fn open(
        args: &Args,
        meta: &Generation,
        checkpoint: Value,
        writer: &mut Maintenance,
        search: &Path,
    ) -> Result<Self> {
        let dir = PathBuf::from(&args.dir);
        let original = meta.payload.as_deref().ok_or("missing ingest payload")?;
        let state = protocol::checkpoint(original)?;
        let sealed = state["phase"] == "sealed_for_merge";
        let eof = if sealed {
            state["eof_payload"].as_str().ok_or("missing sealed EOF")?
        } else {
            original
        };
        let ingest = fs::read(dir.join(protocol::RECEIPT))?;
        let receipt: Value = serde_json::from_slice(&ingest)?;
        let dataset = checkpoint["identity"]["dataset"]
            .as_str()
            .ok_or("missing dataset")?
            .to_owned();
        let documents = checkpoint["cursor"]["line"]
            .as_u64()
            .ok_or("missing population")?;
        let conversion = &receipt["conversion"];
        let segments = receipt["segments"]
            .as_array()
            .ok_or("missing initial inventory")?;
        if receipt["totals"]["segments"] != segments.len()
            || receipt["totals"]["labeled"] != checkpoint["cursor"]["labeled"]
            || receipt["totals"]["promotion_failures"] != checkpoint["cursor"]["promotion_failures"]
            || receipt["batch_size"] != checkpoint["identity"]["bounds"]["batch_size"]
            || receipt["batch_bytes"] != checkpoint["identity"]["bounds"]["batch_bytes"]
            || conversion["policy"] != "osm-shape-v1"
            || checkpoint["phase"] != "eof"
            || receipt["version"] != 2
            || receipt["eof_payload_sha256"] != digest(eof.as_bytes())
            || receipt["manifest_sha256"] != checkpoint["identity"]["manifest_sha256"]
            || receipt["batches_sha256"] != checkpoint["batches_sha256"]
            || receipt["batches_sha256"] != file_sha(&dir.join("batches.jsonl"))?
            || receipt["totals"]["committed"] != documents
            || conversion["counts"]["admitted"] != documents
            || receipt["totals"]["dataset"] != dataset
            || conversion["dataset"] != dataset
            || conversion["files"]["features.geojsonseq"] != checkpoint["prefix_sha256"]
            || dataset
                != format!(
                    "osm:osm-shape-v1:{}:{}",
                    conversion["source_sha256"]
                        .as_str()
                        .ok_or("missing source")?,
                    checkpoint["prefix_sha256"]
                        .as_str()
                        .ok_or("missing stream digest")?
                )
        {
            return Err("inconsistent EOF evidence".into());
        }
        let current = inventory(meta, documents)?;
        if !sealed && current != receipt["segments"] {
            return Err(
                "original segment set changed; cannot establish a pre-merge baseline".into(),
            );
        }
        if dir.join(ENDPOINT).try_exists()? && (!sealed || meta.segments.len() > args.target) {
            return Err("premature merge endpoint".into());
        }

        let merge = std::env::current_exe()?;
        let mut profile = Profile::new(conversion)?;
        if checkpoint["identity"].get("rows").is_some() {
            profile.bind_schema(
                checkpoint["identity"]["schema_sha256"]
                    .as_str()
                    .ok_or("missing declaration digest")?,
            );
        }
        let parameters =
            json!({"target":args.target, "segments":args.segments, "threads":args.threads});
        let binding = json!({
            "version":1, "dataset": dataset, "committed": documents,
            "eof_payload_sha256":receipt["eof_payload_sha256"],
            "ingest_sha256":digest(&ingest), "initial_segments_sha256":sha(&receipt["segments"])?,
            "profile_sha256":sha(&serde_json::to_value(&profile)?)?,
            "search_sha256":file_sha(search)?, "merge_sha256":file_sha(&merge)?,
            "parameters":parameters,
        });
        let path = dir.join(BEFORE);
        let bytes = if sealed {
            // Never reconstruct missing pre-merge evidence from a later layout.
            fs::read(&path)
                .map_err(|e| format!("missing sealed evidence {}: {e}", path.display()))?
        } else {
            let answers = profile.run(search, &dir, &dataset)?;
            if binding["search_sha256"] != file_sha(search)?
                || binding["ingest_sha256"] != file_sha(&dir.join(protocol::RECEIPT))?
            {
                return Err("inputs changed during pre-merge profile".into());
            }
            let evidence = json!({"binding":binding, "profile":profile, "answers":answers});
            let bytes = serde_json::to_vec_pretty(&evidence)?;
            publish(&path, &bytes)?;
            bytes
        };
        let before_sha = digest(&bytes);
        let seal = json!({
            "phase":"sealed_for_merge", "eof_payload":eof,
            "ingest_sha256":binding["ingest_sha256"], "binding":binding,
            "before_sha256":before_sha,
        });
        let payload = format!("{}{seal}", protocol::PREFIX);
        if sealed && original != payload {
            return Err(
                "seal mismatch: baseline, profile, binaries or merge parameters changed".into(),
            );
        }
        let baseline: Value = serde_json::from_slice(&bytes)?;
        if baseline["binding"] != binding || baseline["profile"] != serde_json::to_value(&profile)?
        {
            return Err("pre-merge evidence belongs to a different build or profile".into());
        }
        if !sealed {
            let prepared = writer.prepare(&payload)?;
            #[cfg(test)]
            super::interrupt("before-seal");
            prepared.publish()?;
            #[cfg(test)]
            super::interrupt("after-seal");
        }
        Ok(Self {
            payload,
            dir,
            search: search.to_owned(),
            profile,
            dataset,
            documents,
            baseline,
            before_sha,
            parameters,
        })
    }

    pub(super) fn layout(&self, meta: &Generation) -> Result<String> {
        if meta.payload.as_deref() != Some(&self.payload) {
            return Err("merge did not preserve the sealed payload".into());
        }
        sha(&inventory(meta, self.documents)?)
    }

    pub(super) fn record_round(
        &self,
        start: Instant,
        input: &str,
        count: usize,
        meta: &Generation,
    ) -> Result<()> {
        let receipt = json!({
            "version":1, "seal_sha256":digest(self.payload.as_bytes()),
            "parameters":self.parameters, "elapsed_ns":start.elapsed().as_nanos(),
            "committed":self.documents, "input_segments":count, "input_sha256":input,
            "output_segments":meta.segments.len(), "output_sha256":self.layout(meta)?,
        });
        publish(
            &self.dir.join(format!("merge-round-{input}.json")),
            &serde_json::to_vec_pretty(&receipt)?,
        )
    }

    pub(super) fn finish(&self, writer: &Maintenance, target: usize) -> Result<()> {
        let meta = writer.generation()?;
        let final_sha = self.layout(&meta)?;
        if meta.segments.len() > target {
            return Err("merge target not reached".into());
        }
        let binding = &self.baseline["binding"];
        let answers = self.profile.run(&self.search, &self.dir, &self.dataset)?;
        if self.before_sha != file_sha(&self.dir.join(BEFORE))?
            || binding["search_sha256"] != file_sha(&self.search)?
            || binding["ingest_sha256"] != file_sha(&self.dir.join(protocol::RECEIPT))?
        {
            return Err("sealed inputs changed during final verification".into());
        }
        if answers != self.baseline["answers"] {
            return Err("reopened answers differ from the sealed baseline".into());
        }
        let receipt = json!({
            "version":1, "seal_sha256":digest(self.payload.as_bytes()), "before_sha256":self.before_sha,
            "binding":binding, "final_segments":meta.segments.len(), "final_segments_sha256":final_sha,
            "answers":answers,
        });
        publish(
            &self.dir.join(ENDPOINT),
            &serde_json::to_vec_pretty(&receipt)?,
        )
    }
}
