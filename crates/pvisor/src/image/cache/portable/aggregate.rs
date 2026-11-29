//! Canonical Image Pack V1 content placement.
use super::binary::{SourceContent, SourceEntry};
use super::content::{
    DATA_FRAME_BYTES, Data, MAX_PACK_FRAME_RAW, SMALL_FILE_BYTES, Slot, validate_slots,
};
use super::frames::{self, Digest, FrameRef};
use super::*;
use bincode::{Decode, Encode};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeSet, btree_map::Entry};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;

const MAX_BLOB_FRAMES: usize = 4096;

#[derive(Clone, Copy)]
pub(super) struct Span {
    segment: usize,
    offset: u64,
    length: usize,
}

/// Private scratch files shared by many chunks or frames. Each segment fits
/// within the pack object limit and the process's active file size limit.
pub(super) struct Spool {
    directory: tempfile::TempDir,
    file: File,
    segment: usize,
    len: u64,
    limit: u64,
}

impl Spool {
    fn open(directory: &Path) -> anyhow::Result<Self> {
        let directory = tempfile::tempdir_in(directory)?;
        let file = Self::create_segment(directory.path(), 0)?;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit initializes this writable structure on success.
        let limit = if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) } == 0 {
            (MAX_OBJECT as u64).min(limit.rlim_cur)
        } else {
            MAX_OBJECT as u64
        };
        Ok(Self {
            directory,
            file,
            segment: 0,
            len: 0,
            limit,
        })
    }

    fn create_segment(directory: &Path, segment: usize) -> anyhow::Result<File> {
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.join(segment.to_string()))?)
    }

    fn append(&mut self, bytes: &[u8]) -> anyhow::Result<Span> {
        let length = bytes.len() as u64;
        ensure!(
            length <= self.limit,
            "Image Pack scratch data exceeds file size limit"
        );
        if self.len + length > self.limit {
            let segment = self.segment + 1;
            self.file = Self::create_segment(self.directory.path(), segment)?;
            self.segment = segment;
            self.len = 0;
        }
        let span = Span {
            segment: self.segment,
            offset: self.len,
            length: bytes.len(),
        };
        self.file.write_all_at(bytes, span.offset)?;
        self.len += length;
        Ok(span)
    }

    fn read_into(&self, span: Span, bytes: &mut [u8]) -> anyhow::Result<()> {
        debug_assert_eq!(bytes.len(), span.length);
        let archived;
        let file = if span.segment == self.segment {
            &self.file
        } else {
            archived = File::open(self.directory.path().join(span.segment.to_string()))?;
            &archived
        };
        file.read_exact_at(bytes, span.offset)?;
        Ok(())
    }

    fn read(&self, span: Span) -> anyhow::Result<Vec<u8>> {
        let mut bytes = vec![0; span.length];
        self.read_into(span, &mut bytes)?;
        Ok(bytes)
    }
}

#[cfg(test)]
#[test]
fn scratch_segments_keep_previous_ranges_readable() {
    let directory = tempfile::tempdir().unwrap();
    let mut spool = Spool::open(directory.path()).unwrap();
    spool.limit = 8;
    let first = spool.append(b"first").unwrap();
    let second = spool.append(b"two").unwrap();
    let third = spool.append(b"third").unwrap();
    assert_eq!(first.segment, second.segment);
    assert_ne!(first.segment, third.segment);
    assert_eq!(spool.read(second).unwrap(), b"two");
    assert_eq!(spool.read(third).unwrap(), b"third");
    assert_eq!(spool.read(first).unwrap(), b"first");
}

struct EncodedFrames {
    spool: Spool,
    spans: BTreeMap<Digest, Span>,
}

impl EncodedFrames {
    fn stage(&mut self, offsets: Vec<u32>, bytes: Vec<u8>) -> anyhow::Result<(FrameRef, Span)> {
        let count = offsets.len() - 1;
        let (reference, encoded) = frames::compress(&Data::Slots { offsets, bytes }, count as u64)?;
        let data = match self.spans.entry(reference.digest) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(self.spool.append(&encoded)?),
        };
        Ok((reference, data))
    }
}

pub(super) struct SourceChunks {
    spool: Spool,
    spans: BTreeMap<String, Span>,
    frames: EncodedFrames,
    encoded_large: Option<BTreeMap<String, (FrameRef, Span)>>,
}

impl SourceChunks {
    pub(super) fn open(directory: &Path, preencode: bool) -> anyhow::Result<Self> {
        Ok(Self {
            spool: Spool::open(directory)?,
            spans: BTreeMap::new(),
            frames: EncodedFrames {
                spool: Spool::open(directory)?,
                spans: BTreeMap::new(),
            },
            encoded_large: preencode.then(BTreeMap::new),
        })
    }

    pub(super) fn insert(
        &mut self,
        digest: String,
        bytes: Vec<u8>,
        large: bool,
    ) -> anyhow::Result<()> {
        // Large chunks already have their final single-slot frame shape. Small
        // chunks still need grouping, including when they share a large tail's digest.
        if large && let Some(map) = &mut self.encoded_large {
            if let Entry::Vacant(entry) = map.entry(digest) {
                let size = u32::try_from(bytes.len())?;
                entry.insert(self.frames.stage(vec![0, size], bytes)?);
            }
            return Ok(());
        }
        if let Entry::Vacant(entry) = self.spans.entry(digest) {
            entry.insert(self.spool.append(&bytes)?);
        }
        Ok(())
    }

    fn read(&self, digest: &str) -> anyhow::Result<Vec<u8>> {
        self.spool.read(
            *self
                .spans
                .get(digest)
                .context("missing staged source chunk")?,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
pub(super) struct Blob {
    digest: Digest,
    bytes: u64,
}

impl Blob {
    fn key(&self) -> String {
        let hex = crate::util::encode_hex(&self.digest);
        format!("data/blobs/{}/{}/{hex}", &hex[..2], &hex[2..4])
    }
}

#[derive(Clone, Debug, Encode, Decode)]
pub(super) struct Packed {
    blob: Blob,
    frame: FrameRef,
    slot: u32,
}

impl Packed {
    #[cfg(test)]
    pub(super) fn object(&self) -> (String, u64) {
        (self.blob.key(), self.blob.bytes)
    }
}

#[derive(Clone, Debug, Encode, Decode)]
pub(super) struct Chunk {
    blob: Blob,
    frame: FrameRef,
    digest: Digest,
    pub bytes: u32,
}

impl Chunk {
    pub(super) fn allocation_bytes() -> usize {
        std::mem::size_of::<Self>()
    }
}

/// A published payload can be recreated from the private, encoded frames
/// retained by the planner. Other stores still read their staged blob file.
pub(super) enum Upload {
    File(PathBuf),
    Recipe(Recipe),
}

pub(super) struct Recipe {
    blob: Blob,
    frames: Vec<Span>,
    seek_table: Vec<u8>,
}

impl Recipe {
    pub(super) fn encoded_bytes(&self) -> u64 {
        self.blob.bytes
    }

    pub(super) fn publish(
        &self,
        key: &str,
        pool: &crate::image::cache::pool::PoolStorage,
        spool: &Spool,
        directories: Option<&Mutex<BTreeSet<PathBuf>>>,
    ) -> anyhow::Result<()> {
        pool.put_blob(
            key,
            self.blob.bytes,
            &self.blob.digest,
            directories,
            |file| self.write_to(spool, file),
        )
    }

    fn write_to(&self, spool: &Spool, mut writer: impl std::io::Write) -> anyhow::Result<()> {
        let mut hash = Sha256::new();
        let largest = self
            .frames
            .iter()
            .map(|frame| frame.length)
            .max()
            .unwrap_or(0);
        let mut buffer = vec![0; largest];
        let mut length = self.seek_table.len() as u64;
        for &frame in &self.frames {
            let encoded = &mut buffer[..frame.length];
            spool.read_into(frame, encoded)?;
            writer.write_all(encoded)?;
            hash.update(&*encoded);
            length += encoded.len() as u64;
        }
        writer.write_all(&self.seek_table)?;
        hash.update(&self.seek_table);
        ensure!(
            length == self.blob.bytes && Digest::from(hash.finalize()) == self.blob.digest,
            "staged blob recipe digest mismatch"
        );
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Plan {
    small: BTreeMap<Vec<u8>, BTreeMap<String, Packed>>,
    pub large: BTreeMap<String, Vec<Chunk>>,
    pub uploads: BTreeMap<String, Upload>,
    pub frame_data: Option<Spool>,
    pub objects: BTreeMap<String, u64>,
}

impl Plan {
    pub(super) fn small(&self, path: &[u8], digest: &str) -> &Packed {
        &self.small[parent(path)][digest]
    }
}

fn parent(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|b| *b == b'/')
        .map_or(&[], |i| &path[..i])
}

enum Placement {
    Small {
        directory: Vec<u8>,
        files: Vec<String>,
    },
    Large(Digest, u32),
}

struct Pending {
    reference: FrameRef,
    data: Span,
    raw: usize,
    placement: Placement,
}

#[derive(Default)]
struct Tail {
    frames: Vec<Pending>,
    raw: usize,
    encoded: usize,
}

impl Tail {
    fn append(
        &mut self,
        frame: Pending,
        writer: &mut Planner,
        mut chunks: Option<&mut Vec<Chunk>>,
    ) -> anyhow::Result<()> {
        if !self.frames.is_empty()
            && (self.raw + frame.raw > writer.target
                || self.encoded
                    + frame.reference.encoded as usize
                    + frames::seek_table_bytes(self.frames.len() + 1)
                    > MAX_OBJECT)
        {
            writer.seal(std::mem::take(self), chunks.as_deref_mut())?;
        }
        self.raw += frame.raw;
        self.encoded += frame.reference.encoded as usize;
        self.frames.push(frame);
        if self.raw == writer.target || self.frames.len() == MAX_BLOB_FRAMES {
            writer.seal(std::mem::take(self), chunks)?;
        }
        Ok(())
    }
}

struct Planner {
    staging: PathBuf,
    source: SourceChunks,
    target: usize,
    output: Plan,
    recipes: bool,
}

impl Planner {
    fn stage(
        &mut self,
        offsets: Vec<u32>,
        bytes: Vec<u8>,
        placement: Placement,
    ) -> anyhow::Result<Pending> {
        let raw = bytes.len();
        let (reference, data) = self.source.frames.stage(offsets, bytes)?;
        Ok(Pending {
            reference,
            data,
            raw,
            placement,
        })
    }

    fn seal(&mut self, tail: Tail, mut chunks: Option<&mut Vec<Chunk>>) -> anyhow::Result<()> {
        if tail.frames.is_empty() {
            return Ok(());
        }
        let mut object_hash = self.recipes.then(Sha256::new);
        let mut layout = frames::FrameLayout::default();
        let mut bytes = Vec::new();
        let recipe_frames = self
            .recipes
            .then(|| tail.frames.iter().map(|frame| frame.data).collect());
        let mut refs = Vec::with_capacity(tail.frames.len());
        let mut encoded = Vec::new();
        for frame in tail.frames {
            encoded.resize(frame.data.length, 0);
            self.source
                .frames
                .spool
                .read_into(frame.data, &mut encoded)?;
            let reference = layout.append(frame.reference, &encoded)?;
            if let Some(hash) = &mut object_hash {
                hash.update(&encoded);
            } else {
                bytes.extend_from_slice(&encoded);
            }
            refs.push((reference, frame.placement));
        }
        // Recipe publication needs the complete digest here, but can replay
        // the authenticated frame ranges later when the upload worker runs.
        let size = layout.append_seek_table(&mut bytes)?;
        let digest = match object_hash {
            Some(mut hash) => {
                hash.update(&bytes);
                hash.finalize().into()
            }
            None => frames::digest(&bytes),
        };
        let blob = Blob {
            digest,
            bytes: size as u64,
        };
        let key = blob.key();
        if !self.output.uploads.contains_key(&key) {
            let upload = if let Some(frames) = recipe_frames {
                Upload::Recipe(Recipe {
                    blob: blob.clone(),
                    frames,
                    seek_table: bytes,
                })
            } else {
                let path = self
                    .staging
                    .join("blobs")
                    .join(crate::util::encode_hex(&blob.digest));
                fs::write(&path, bytes)?;
                Upload::File(path)
            };
            self.output.uploads.insert(key.clone(), upload);
            self.output.objects.insert(key, blob.bytes);
        }
        for (frame, placement) in refs {
            match placement {
                Placement::Small { directory, files } => {
                    let placements = self.output.small.entry(directory).or_default();
                    for (slot, digest) in files.into_iter().enumerate() {
                        placements.insert(
                            digest,
                            Packed {
                                blob: blob.clone(),
                                frame: frame.clone(),
                                slot: slot as u32,
                            },
                        );
                    }
                }
                Placement::Large(digest, bytes) => {
                    chunks
                        .as_deref_mut()
                        .context("missing large file placement")?
                        .push(Chunk {
                            blob: blob.clone(),
                            frame,
                            digest,
                            bytes,
                        });
                }
            }
        }
        Ok(())
    }

    fn directory(&mut self, directory: &[u8], files: &[&str]) -> anyhow::Result<Tail> {
        let mut tail = Tail::default();
        let mut seen = BTreeSet::new();
        let mut slots = Vec::new();
        let mut offsets = vec![0];
        let mut data = Vec::new();
        for &file in files {
            if !seen.insert(file) {
                continue;
            }
            let bytes = self.source.read(file)?;
            if !slots.is_empty()
                && (data.len() + bytes.len() > DATA_FRAME_BYTES || slots.len() == 1024)
            {
                let frame = self.stage(
                    std::mem::replace(&mut offsets, vec![0]),
                    std::mem::take(&mut data),
                    Placement::Small {
                        directory: directory.to_vec(),
                        files: std::mem::take(&mut slots),
                    },
                )?;
                tail.append(frame, self, None)?;
            }
            data.extend_from_slice(&bytes);
            offsets.push(data.len() as u32);
            slots.push(file.into());
        }
        if !slots.is_empty() {
            let frame = self.stage(
                offsets,
                data,
                Placement::Small {
                    directory: directory.to_vec(),
                    files: slots,
                },
            )?;
            tail.append(frame, self, None)?;
        }
        Ok(tail)
    }
}

pub(super) fn plan(
    entries: &[SourceEntry],
    contents: &BTreeMap<String, SourceContent>,
    staging: &Path,
    source: SourceChunks,
    packing: format::Packing,
    recipes: bool,
) -> anyhow::Result<Plan> {
    fs::create_dir(staging.join("blobs"))?;
    let mut writer = Planner {
        staging: staging.into(),
        source,
        target: packing.target(),
        output: Plan::default(),
        recipes,
    };
    let mut directories = BTreeMap::<&[u8], Vec<&str>>::new();
    for entry in entries {
        match &entry.metadata {
            Response::Metadata { kind, .. } if kind == "directory" => {
                directories.entry(&entry.path).or_default();
            }
            _ => {
                if let Some(digest) = &entry.content
                    && (1..=SMALL_FILE_BYTES).contains(&contents[digest].size)
                {
                    directories
                        .entry(parent(&entry.path))
                        .or_default()
                        .push(digest);
                }
            }
        }
    }
    // Reverse lexical order visits descendants first; reversing each sibling
    // list restores byte order when their unsealed tails reach the parent.
    let mut children = BTreeMap::<&[u8], Vec<Tail>>::new();
    for (directory, files) in directories.into_iter().rev() {
        let mut tail = writer.directory(directory, &files)?;
        for child in children.remove(directory).into_iter().flatten().rev() {
            for frame in child.frames {
                tail.append(frame, &mut writer, None)?;
            }
        }
        if directory.is_empty() {
            writer.seal(tail, None)?;
        } else if !tail.frames.is_empty() {
            children.entry(parent(directory)).or_default().push(tail);
        }
    }
    for (file, content) in contents {
        if content.size <= SMALL_FILE_BYTES {
            continue;
        }
        let mut chunks = Vec::with_capacity(content.chunks.len());
        let mut tail = Tail::default();
        for (digest, length) in &content.chunks {
            let placement = Placement::Large(frames::parse_digest(digest)?, *length);
            let frame = if let Some((reference, data)) = writer
                .source
                .encoded_large
                .as_ref()
                .and_then(|map| map.get(digest))
                .cloned()
            {
                Pending {
                    reference,
                    data,
                    raw: *length as usize,
                    placement,
                }
            } else {
                let bytes = writer.source.read(digest)?;
                writer.stage(vec![0, *length], bytes, placement)?
            };
            tail.append(frame, &mut writer, Some(&mut chunks))?;
        }
        writer.seal(tail, Some(&mut chunks))?;
        writer.output.large.insert(file.clone(), chunks);
    }
    let mut result = writer.output;
    if recipes {
        result.frame_data = Some(writer.source.frames.spool);
    }
    Ok(result)
}

impl PortableCache {
    pub(super) fn read_v1_packed(
        &self,
        packed: &Packed,
        digest: &Digest,
        size: u64,
        offset: u64,
        end: u64,
    ) -> anyhow::Result<Slot> {
        self.read_v1_slot(
            &packed.blob,
            &packed.frame,
            packed.slot,
            digest,
            size,
            offset,
            end,
            MAX_PACK_FRAME_RAW,
        )
    }

    pub(super) fn read_v1_chunk(
        &self,
        chunk: &Chunk,
        offset: u64,
        end: u64,
    ) -> anyhow::Result<Slot> {
        ensure!(
            chunk.frame.count == 1,
            "invalid large-file frame slot count"
        );
        self.read_v1_slot(
            &chunk.blob,
            &chunk.frame,
            0,
            &chunk.digest,
            u64::from(chunk.bytes),
            offset,
            end,
            frames::MAX_FRAME_RAW,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn read_v1_slot(
        &self,
        blob: &Blob,
        frame: &FrameRef,
        slot: u32,
        digest: &Digest,
        size: u64,
        offset: u64,
        end: u64,
        limit: usize,
    ) -> anyhow::Result<Slot> {
        let decoded = self.load_data_frame(&blob.key(), blob.bytes, frame, limit)?;
        let range = slot_range(&decoded.value, slot)?;
        let value = slot_bytes(&decoded.value, slot)?;
        ensure!(value.len() as u64 == size, "blob slot length mismatch");
        decoded.verify_slot(slot, digest, value)?;
        ensure!(
            offset <= end && end <= size,
            "blob slot range out of bounds"
        );
        Ok(Slot::new(
            decoded,
            range.start + offset as usize,
            range.start + end as usize,
        ))
    }
}

fn slot_range(data: &Data, slot: u32) -> anyhow::Result<std::ops::Range<usize>> {
    let Data::Slots { offsets, .. } = data else {
        bail!("invalid Image Pack slot frame")
    };
    let slot = slot as usize;
    ensure!(
        slot < offsets.len().saturating_sub(1),
        "blob slot out of range"
    );
    Ok(offsets[slot] as usize..offsets[slot + 1] as usize)
}

fn slot_bytes(data: &Data, slot: u32) -> anyhow::Result<&[u8]> {
    let Data::Slots { bytes, .. } = data else {
        bail!("invalid Image Pack slot frame")
    };
    Ok(&bytes[slot_range(data, slot)?])
}

#[derive(Default)]
pub(super) struct Reachable(BTreeMap<String, (Blob, BTreeMap<u64, ReachableFrame>)>);

struct ReachableFrame {
    frame: FrameRef,
    slots: BTreeMap<u32, (Digest, u64)>,
}

impl Reachable {
    pub(super) fn packed(
        &mut self,
        packed: Packed,
        digest: Digest,
        size: u64,
    ) -> anyhow::Result<()> {
        self.add(packed.blob, packed.frame, packed.slot, digest, size)
    }

    pub(super) fn chunk(&mut self, chunk: Chunk) -> anyhow::Result<()> {
        ensure!(
            chunk.frame.count == 1,
            "invalid large-file frame slot count"
        );
        self.add(
            chunk.blob,
            chunk.frame,
            0,
            chunk.digest,
            u64::from(chunk.bytes),
        )
    }

    fn add(
        &mut self,
        blob: Blob,
        frame: FrameRef,
        slot: u32,
        digest: Digest,
        size: u64,
    ) -> anyhow::Result<()> {
        let (stored, frames) = self
            .0
            .entry(blob.key())
            .or_insert_with(|| (blob.clone(), BTreeMap::new()));
        ensure!(*stored == blob, "inconsistent blob reference");
        let stored = frames
            .entry(frame.offset)
            .or_insert_with(|| ReachableFrame {
                frame: frame.clone(),
                slots: BTreeMap::new(),
            });
        ensure!(stored.frame == frame, "inconsistent blob frame reference");
        let value = (digest, size);
        let first = stored.slots.entry(slot).or_insert(value);
        ensure!(*first == value, "inconsistent blob slot reference");
        Ok(())
    }

    pub(super) fn inventory(&self) -> impl Iterator<Item = (&str, u64)> {
        self.0
            .iter()
            .map(|(key, (blob, _))| (key.as_str(), blob.bytes))
    }

    pub(super) fn verify(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let (blob, reachable) = self.0.get(key).context("unreachable exported blob")?;
        ensure!(
            bytes.len() as u64 == blob.bytes && frames::digest(bytes) == blob.digest,
            "blob object digest mismatch"
        );
        let (payload, table) = frames::seek_table(bytes)?;
        ensure!(
            table.len() == reachable.len() && table.len() <= MAX_BLOB_FRAMES,
            "unreachable or missing blob frame"
        );
        let mut offset = 0;
        for (row, reference) in table.iter().zip(reachable.values()) {
            let frame = &reference.frame;
            let encoded = u32::from_le_bytes(row[..4].try_into()?);
            let decoded = u32::from_le_bytes(row[4..].try_into()?);
            ensure!(
                frame.offset == offset && frame.encoded == encoded && frame.decoded == decoded,
                "blob seek table disagrees with index"
            );
            frames::validate(frame, payload.len() as u64, frames::MAX_FRAME_RAW)?;
            let end = offset + u64::from(frame.encoded);
            let data: Data = frames::unpack(frame, &payload[offset as usize..end as usize])?;
            let Data::Slots { offsets, bytes } = &data else {
                bail!("invalid Image Pack slot frame")
            };
            validate_slots(frame.count, offsets, bytes)?;
            ensure!(
                reference.slots.len() as u64 == frame.count,
                "unreachable or missing blob slot"
            );
            for (&slot, (digest, size)) in &reference.slots {
                let value = slot_bytes(&data, slot)?;
                ensure!(
                    value.len() as u64 == *size && frames::digest(value) == *digest,
                    "blob slot digest or length mismatch"
                );
            }
            offset = end;
        }
        ensure!(
            offset == payload.len() as u64,
            "unindexed trailing blob bytes"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::missing_frame(true)]
    #[case::missing_slot(false)]
    fn refuses_unreachable_data_even_with_the_correct_blob_digest(#[case] missing_frame: bool) {
        let mut writer = frames::Writer::default();
        let public = writer
            .push(
                &Data::Slots {
                    offsets: if missing_frame {
                        vec![0, 1]
                    } else {
                        vec![0, 1, 2]
                    },
                    bytes: if missing_frame { vec![1] } else { vec![1, 2] },
                },
                if missing_frame { 1 } else { 2 },
            )
            .unwrap();
        if missing_frame {
            writer
                .push(
                    &Data::Slots {
                        offsets: vec![0, 1],
                        bytes: vec![2],
                    },
                    1,
                )
                .unwrap();
        }
        let bytes = writer.finish().unwrap();
        let blob = Blob {
            digest: frames::digest(&bytes),
            bytes: bytes.len() as u64,
        };
        let key = blob.key();
        let mut reachable = Reachable::default();
        reachable
            .packed(
                Packed {
                    blob,
                    frame: public,
                    slot: 0,
                },
                frames::digest(&[1]),
                1,
            )
            .unwrap();
        let error = reachable.verify(&key, &bytes).unwrap_err();
        assert_eq!(
            error.to_string(),
            if missing_frame {
                "unreachable or missing blob frame"
            } else {
                "unreachable or missing blob slot"
            }
        );
    }
}

#[cfg(test)]
#[test]
fn recipe_planning_preserves_pack_bytes_and_rejects_a_changed_frame() {
    let plan = |recipes, corrupt| -> anyhow::Result<_> {
        let staging = tempfile::tempdir()?;
        fs::create_dir(staging.path().join("blobs"))?;
        let mut planner = Planner {
            staging: staging.path().into(),
            source: SourceChunks::open(staging.path(), false)?,
            target: MAX_OBJECT,
            output: Plan::default(),
            recipes,
        };
        let mut tail = Tail::default();
        let mut chunks = Vec::new();
        for bytes in [
            b"abc".as_slice(),
            b"longer frame".as_slice(),
            b"abc".as_slice(),
        ] {
            let size = bytes.len() as u32;
            let placement = Placement::Large(frames::digest(bytes), size);
            let pending = planner.stage(vec![0, size], bytes.to_vec(), placement)?;
            tail.append(pending, &mut planner, Some(&mut chunks))?;
        }
        if corrupt {
            let span = tail.frames.first().unwrap().data;
            planner
                .source
                .frames
                .spool
                .file
                .write_all_at(&[0], span.offset)?;
        }
        planner.seal(tail, Some(&mut chunks))?;
        let (key, upload) = planner.output.uploads.into_iter().next().unwrap();
        let bytes = match upload {
            Upload::File(path) => fs::read(path)?,
            Upload::Recipe(recipe) => {
                let mut bytes = Vec::new();
                recipe.write_to(&planner.source.frames.spool, &mut bytes)?;
                bytes
            }
        };
        let refs = chunks
            .into_iter()
            .map(|chunk| chunk.frame)
            .collect::<Vec<_>>();
        Ok((key, bytes, refs))
    };
    assert_eq!(plan(true, false).unwrap(), plan(false, false).unwrap());
    assert_eq!(
        plan(true, true).unwrap_err().to_string(),
        "staged frame digest mismatch"
    );
}

#[cfg(test)]
#[test]
fn recipe_materialization_checks_staged_frame_bytes() {
    let staging = tempfile::tempdir().unwrap();
    let mut source = Spool::open(staging.path()).unwrap();
    let (reference, mut encoded) = frames::compress(
        &Data::Slots {
            offsets: vec![0, 3],
            bytes: b"abc".to_vec(),
        },
        1,
    )
    .unwrap();
    let frame = source.append(&encoded).unwrap();
    let mut writer = frames::Writer::default();
    writer.append(reference, &encoded).unwrap();
    let bytes = writer.finish().unwrap();
    let recipe = Recipe {
        blob: Blob {
            digest: frames::digest(&bytes),
            bytes: bytes.len() as u64,
        },
        frames: vec![frame],
        seek_table: bytes[encoded.len()..].to_vec(),
    };
    let mut actual = Vec::new();
    recipe.write_to(&source, &mut actual).unwrap();
    assert_eq!(actual, bytes);
    encoded[0] ^= 1;
    source.file.write_all_at(&encoded, frame.offset).unwrap();
    assert_eq!(
        recipe
            .write_to(&source, std::io::sink())
            .unwrap_err()
            .to_string(),
        "staged blob recipe digest mismatch"
    );
}
