//! Offline composition of closed, immutable candidate directories.
//! A direct import preserves segment IDs and files. A rewrite builds one new
//! segment from the original inputs. Neither operation chooses source policy.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use raddle::{Group, GroupReader};
use tantivy::directory::{Directory, DirectoryLock, MmapDirectory, INDEX_WRITER_LOCK, META_LOCK};
use tantivy::index::SegmentComponent;
use tantivy::indexer::{merge_indices, NoMergePolicy};
use tantivy::schema::Schema;
use tantivy::{
    Index, IndexMeta, IndexSettings, IndexWriter, Result, SegmentPlugin, SegmentReader,
    TantivyError,
};
use tantivy_spatial::cell_index_reader::CellIndexReader;
use tantivy_spatial::edge_reader::EdgeReader;
use tantivy_spatial::plane::Plane;
use tantivy_spatial::sphere::Sphere;

use crate::spatial::SpatialFieldReader;
use crate::{index_builder, open_index_with_plugins, OpaqueGeoJson};

type Plugins = Vec<Arc<dyn SegmentPlugin>>;

/// Physical layout of a new, independently owned candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Preserve every input segment. No input may have delete metadata.
    Direct,
    /// Rewrite the live documents of the inputs into one new segment.
    Rewrite,
}

fn invalid(why: impl Into<String>) -> TantivyError {
    TantivyError::InvalidArgument(why.into())
}

// Use the same built-ins and persisted extensions as Tantivy GC. On
// deserialization temp stores are untracked, but list_segment_files still
// includes a *candidate* .0.del even when a segment has never had deletes.
fn components(meta: &IndexMeta) -> BTreeSet<PathBuf> {
    let mut paths = meta.list_segment_files();
    for segment in &meta.segments {
        if segment.delete_opstamp().is_none() {
            paths.remove(&segment.relative_path(SegmentComponent::Delete));
        }
    }
    paths.into_iter().collect()
}

fn inventory(path: &Path, index: &Index, files: &BTreeSet<PathBuf>) -> Result<()> {
    let directory = index.directory();
    let mut managed = directory.list_managed_files();
    let mut missing = Vec::new();
    let mut unmanaged = Vec::new();
    let mut damaged = Vec::new();
    let mut unexpected = BTreeSet::new();
    let meta = Path::new("meta.json");
    // meta.json is managed too, but has no Tantivy footer.
    if !managed.remove(meta) {
        unmanaged.push(meta);
    }
    for file in files {
        if !managed.remove(file) {
            unmanaged.push(file.as_path());
        }
        match fs::symlink_metadata(path.join(file)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(file),
            Err(e) => return Err(e.into()),
            // The pinned footer parser reads two trailing u32s but only
            // guards len < 4. Reject short tails before either footer read.
            // validate_checksum checks CRC but not footer compatibility.
            Ok(info)
                if !info.is_file()
                    || info.len() < 8
                    || directory.open_read(file).is_err()
                    || !matches!(directory.validate_checksum(file), Ok(true)) =>
            {
                damaged.push(file)
            }
            Ok(_) => (),
        }
    }
    // A closed candidate has neither retired managed files nor unregistered
    // disk files. The two lazy lock files are not part of the committed set.
    let control_files = [
        meta,
        Path::new(".managed.json"),
        &INDEX_WRITER_LOCK.filepath,
        &META_LOCK.filepath,
    ];
    unexpected.extend(managed);
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let file = PathBuf::from(entry.file_name());
        if !files.contains(&file)
            && (!entry.file_type()?.is_file() || !control_files.contains(&file.as_path()))
        {
            unexpected.insert(file);
        }
    }
    if !missing.is_empty() || !unmanaged.is_empty() || !damaged.is_empty() || !unexpected.is_empty()
    {
        return Err(invalid(format!(
            "{path:?}: missing={missing:?}, unmanaged={unmanaged:?}, damaged={damaged:?}, unexpected={unexpected:?}"
        )));
    }
    Ok(())
}

fn validate_readers(index: &Index, meta: &IndexMeta) -> Result<()> {
    // A Raddle declaration has already validated its schema in the factory.
    // A registered Raddle reader already validated its retained files. Resolve
    // the typed state here too; the spatial readers below still open by name.
    let rows = Group::from_schema(&meta.schema).is_ok();
    for segment in &meta.segments {
        let reader = SegmentReader::open(&index.segment(segment.clone()))?;
        reader.get_store_reader(1)?;
        if reader.num_docs() != segment.num_docs() {
            return Err(invalid(format!(
                "delete count mismatch for {:?}",
                segment.id()
            )));
        }
        if rows {
            GroupReader::open(&reader)?;
        }
        for (field, entry) in meta.schema.fields() {
            let Some(surface) = OpaqueGeoJson::index_name(entry)? else {
                continue;
            };
            let data = SpatialFieldReader::open(&reader, field)?
                .ok_or_else(|| invalid(format!("missing spatial field {}", entry.name())))?;
            let cells =
                CellIndexReader::open_with_doc_ids(data.cells_bytes(), data.doc_ids_bytes())?;
            if cells.cell_count() != 0 && !cells.has_doc_ids() {
                return Err(invalid("missing spatial document ids"));
            }
            match surface {
                "sphere" => {
                    EdgeReader::<Sphere>::open(data.edges_bytes())?;
                }
                "plane" => {
                    EdgeReader::<Plane>::open(data.edges_bytes())?;
                }
                _ => return Err(invalid(format!("unsupported spatial surface {surface}"))),
            }
        }
    }
    Ok(())
}

fn lock(path: &Path) -> Result<DirectoryLock> {
    // Don't leave lock files in arbitrary non-index directories or follow
    // links to another candidate's lock or metadata.
    if !fs::symlink_metadata(path.join("meta.json"))?.is_file() {
        return Err(invalid(format!("{path:?}: expected a regular meta.json")));
    }
    for file in [
        INDEX_WRITER_LOCK.filepath.as_path(),
        Path::new(".managed.json"),
    ] {
        match fs::symlink_metadata(path.join(file)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(info) if !info.is_file() => {
                return Err(invalid(format!("{path:?}: invalid {file:?}")))
            }
            Ok(_) => (),
        }
    }
    Ok(MmapDirectory::open(path)?.acquire_lock(&INDEX_WRITER_LOCK)?)
}

struct Snapshot {
    index: Index,
    meta: IndexMeta,
    files: BTreeSet<PathBuf>,
    extensions: BTreeSet<String>,
}

impl Snapshot {
    fn open(path: &Path, factory: impl FnOnce(&Schema) -> Result<Plugins>) -> Result<Self> {
        let index = open_index_with_plugins(path, factory)?;
        let meta = index.load_metas()?;
        let extensions: BTreeSet<_> = meta.persisted_custom_extensions.iter().cloned().collect();
        if extensions.len() != meta.persisted_custom_extensions.len()
            || extensions
                .iter()
                .any(|ext| ext.is_empty() || ext.contains(['/', '\\']) || ext.ends_with(".del"))
        {
            return Err(invalid(format!("{path:?}: invalid persisted extensions")));
        }
        let mut ids = BTreeSet::new();
        for segment in &meta.segments {
            if !ids.insert(segment.id()) {
                return Err(invalid(format!(
                    "{path:?}: duplicate segment {:?}",
                    segment.id()
                )));
            }
            if segment.max_doc() == 0
                || segment.num_deleted_docs() > segment.max_doc()
                || segment.delete_opstamp().is_some() != segment.has_deletes()
            {
                return Err(invalid(format!(
                    "{path:?}: invalid document count or delete metadata"
                )));
            }
        }
        let files = components(&meta);
        inventory(path, &index, &files)?;
        validate_readers(&index, &meta)?;
        Ok(Self {
            index,
            meta,
            files,
            extensions,
        })
    }

    fn require_delete_free(&self) -> Result<()> {
        // A source opstamp can collide with a later commit in the new index,
        // causing that commit's deletes to be skipped for this segment.
        if self
            .meta
            .segments
            .iter()
            .any(|s| s.delete_opstamp().is_some())
        {
            return Err(invalid("delete metadata requires a rewriting merge"));
        }
        Ok(())
    }

    fn check_contract(
        &self,
        schema: &Schema,
        settings: &IndexSettings,
        extensions: &BTreeSet<String>,
    ) -> Result<()> {
        if &self.meta.schema != schema || &self.meta.index_settings != settings {
            return Err(invalid("unexpected schema or index settings"));
        }
        if &self.extensions != extensions {
            return Err(invalid("different persisted extension sets"));
        }
        Ok(())
    }

    fn population(&self) -> u64 {
        self.meta
            .segments
            .iter()
            .map(|s| u64::from(s.num_docs()))
            .sum()
    }
}

/// Validate a closed candidate under its writer lock, without opening a
/// writer. Check all committed component files (including real delete files)
/// and open the built-in, spatial and repeated-row readers. A busy writer,
/// retired files and unrelated directory entries all fail validation.
pub fn validate(
    path: impl AsRef<Path>,
    factory: impl FnOnce(&Schema) -> Result<Plugins>,
) -> Result<()> {
    let path = path.as_ref();
    let _lock = lock(path)?;
    Snapshot::open(path, factory)?;
    Ok(())
}

fn import(inputs: &[Snapshot], destination: &Index) -> Result<()> {
    let mut writer: IndexWriter = destination.writer_with_num_threads(1, 30_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for source in inputs {
        for file in &source.files {
            // atomic_read preserves the original footer; open_read strips it.
            let bytes = source.index.directory().atomic_read(file)?;
            destination.directory().atomic_write(file, &bytes)?;
        }
        for segment in &source.meta.segments {
            // The destination inventory, not the source, must keep the files
            // alive across the collection triggered by the publishing commit.
            let owned = destination.new_segment_meta(segment.id(), segment.max_doc());
            owned.untrack_temp_docstore();
            writer.add_segment(owned)?;
        }
    }
    writer.commit()?;
    writer.wait_merging_threads()
}

fn absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(invalid(format!("destination already exists: {path:?}"))),
    }
}

/// Build a new, independent index from closed on-disk candidates. All inputs
/// must match the caller's schema, settings and plugin declaration. Use the
/// same factory to [open](crate::open_index_with_plugins) the published path.
/// Direct copying buffers one complete component at a time.
///
/// The parent must exist. The caller must reserve the destination name: the
/// final rename is not a concurrent no-clobber protocol. Only a validated
/// index is renamed; failed builds retain their private staging directory.
pub fn compose(
    sources: &[impl AsRef<Path>],
    destination: impl AsRef<Path>,
    schema: &Schema,
    settings: &IndexSettings,
    factory: impl Fn(&Schema) -> Result<Plugins>,
    layout: Layout,
) -> Result<()> {
    let destination = destination.as_ref();
    let name = destination
        .file_name()
        .ok_or_else(|| invalid("expected a destination name"))?;
    if sources.is_empty() {
        return Err(invalid("no source candidates"));
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let target = parent.join(name);
    absent(&target)?;
    let mut paths = BTreeSet::new();
    let mut locks = Vec::new();
    let mut inputs: Vec<Snapshot> = Vec::new();
    let mut ids = BTreeSet::new();
    let mut live = 0u64;
    for source in sources {
        let path = source.as_ref().canonicalize()?;
        if parent.starts_with(&path) || !paths.insert(path.clone()) {
            return Err(invalid(format!(
                "duplicate or nested candidate path: {path:?}"
            )));
        }
        // Lock before loading either metadata or the managed directory snapshot.
        locks.push(lock(&path)?);
        let input = Snapshot::open(&path, &factory)?;
        if layout == Layout::Direct {
            input.require_delete_free()?;
        }
        let first = inputs.first().unwrap_or(&input);
        input.check_contract(schema, settings, &first.extensions)?;
        for segment in &input.meta.segments {
            if !ids.insert(segment.id()) {
                return Err(invalid(format!("duplicate segment {:?}", segment.id())));
            }
        }
        live += input.population();
        inputs.push(input);
    }
    if live == 0 || (layout == Layout::Rewrite && live >= 1 << 31) {
        return Err(invalid(
            "no live documents or population outside one-segment rewrite bounds",
        ));
    }
    let mut staging = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = staging
        .prefix(".riffle-compose-")
        .tempdir_in(parent)?
        .keep();
    let build = || -> Result<()> {
        let output = match layout {
            Layout::Direct => {
                let index = index_builder(schema.clone(), &factory)?
                    .settings(settings.clone())
                    .create_in_dir(&staging)?;
                import(&inputs, &index)?;
                index
            }
            Layout::Rewrite => {
                let indexes: Vec<_> = inputs.iter().map(|s| s.index.clone()).collect();
                merge_indices(&indexes, MmapDirectory::open(&staging)?)?
            }
        };
        output.directory().sync_directory()?;
        drop(output);
        // Both layouts must now have ordinary, delete-free destination metas.
        let result = Snapshot::open(&staging, &factory)?;
        result.require_delete_free()?;
        result.check_contract(schema, settings, &inputs[0].extensions)?;
        let segments = &result.meta.segments;
        let correct_layout = match layout {
            Layout::Direct => {
                segments.len() == ids.len() && segments.iter().all(|s| ids.contains(&s.id()))
            }
            Layout::Rewrite => segments.len() == 1 && !ids.contains(&segments[0].id()),
        };
        if result.population() != live || !correct_layout {
            return Err(invalid("composed segment identity or population mismatch"));
        }
        drop(result);
        absent(&target)?;
        fs::rename(&staging, &target)?;
        Ok(())
    };
    build().map_err(|error| {
        TantivyError::SystemError(format!("composition failed; retained {staging:?}: {error}"))
    })
}
