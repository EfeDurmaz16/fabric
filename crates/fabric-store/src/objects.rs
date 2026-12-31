//! Content-addressed objects on disk.
//!
//! Invariant: a file under `objects/<xx>/<hash>` holds one zstd frame whose
//! decompressed bytes hash to `<hash>`, it reached that name by a flushed
//! temp file that never replaces a file, and nothing rewrites it in place. A
//! reader verifies the hash before it hands bytes out, so a corrupt object is
//! an error and never content.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use fabric_core::id::ChunkId;
use fastcdc::v2020::{AVERAGE_MAX, AVERAGE_MIN, FastCDC, MAXIMUM_MAX, MINIMUM_MIN, StreamCDC};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::ahead::{self, Helpers, ahead};
use crate::durable::{self, Published};

mod lengths;
pub(crate) use lengths::read_siblings;

/// Why an object could not be written or read.
#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    /// A filesystem call failed.
    #[error("{path}: {source}")]
    Io {
        /// The path the call was made on.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// No object file exists for the id.
    #[error("object {id} is not in the store")]
    Missing {
        /// The id that was asked for.
        id: ChunkId,
    },
    /// The object file does not decompress to bytes that hash to its name.
    #[error("object {id} is corrupt")]
    Corrupt {
        /// The id whose file is wrong.
        id: ChunkId,
    },
    /// The path is not a regular file: a symlink, FIFO, socket or device.
    #[error("{path} is not a regular file")]
    NotRegular {
        /// The path.
        path: PathBuf,
    },
    /// The bytes are longer than any object may be.
    #[error("{len} bytes is above the {MAX_OBJECT_LEN} byte object bound")]
    TooLarge {
        /// The length that was offered.
        len: usize,
    },
    /// The chunking parameters break a rule of the chunker.
    #[error("chunk parameters: {0}")]
    BadParams(&'static str),
}

fn io_err(path: &Path, source: io::Error) -> ObjectError {
    ObjectError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Opens `path` for reading when it is a regular file, and returns `None` for anything else.
///
/// The open does not follow a symlink in the last component and does not
/// wait on a FIFO, and the type is read from the open descriptor, so what
/// the caller reads is the file that was checked.
pub(crate) fn open_regular(path: &Path) -> io::Result<Option<File>> {
    Ok(open_regular_with_len(path)?.map(|(file, _)| file))
}

fn open_regular_with_len(path: &Path) -> io::Result<Option<(File, u64)>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::LOOP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    Ok(meta.is_file().then_some((file, meta.len())))
}

/// The largest object a store writes: the bulk frame bound of ADR 0005.
pub const MAX_OBJECT_LEN: u32 = 8 << 20;

const _: () = assert!(MAX_OBJECT_LEN as usize <= MAXIMUM_MAX);

/// How files are cut into objects and how objects are compressed.
///
/// A store records its parameters in the catalog when it is created and uses
/// them for its whole life, so every node that writes the same bytes with the
/// same parameters writes the same object ids. Only `new` builds a value, so
/// every value keeps the chunker's rules and no object exceeds
/// `MAX_OBJECT_LEN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkParams {
    whole_file_limit: u32,
    min_size: u32,
    avg_size: u32,
    max_size: u32,
    zstd_level: i32,
}

impl ChunkParams {
    /// The parameters of ADR 0004: whole files to 8 MiB, then 1, 4 and 8 MiB chunks, zstd 3.
    pub const DEFAULT: ChunkParams = ChunkParams {
        whole_file_limit: 8 << 20,
        min_size: 1 << 20,
        avg_size: 4 << 20,
        max_size: 8 << 20,
        zstd_level: 3,
    };

    /// For frequently edited binaries. Files over 1 MiB use smaller content
    /// boundaries so a local edit can reuse the remainder on another store.
    pub const DELTA: ChunkParams = ChunkParams {
        whole_file_limit: 1 << 20,
        min_size: 128 << 10,
        avg_size: 512 << 10,
        max_size: 1 << 20,
        zstd_level: 3,
    };

    /// Checks the rules of the chunker and of the object bound, and builds the parameters.
    ///
    /// The chunker needs `64 <= min_size <= avg_size <= max_size` and an
    /// average from 256 bytes to 4 MiB; `max_size` and `whole_file_limit`
    /// may not exceed `MAX_OBJECT_LEN`, and the zstd level is 1 to 22.
    pub fn new(
        whole_file_limit: u32,
        min_size: u32,
        avg_size: u32,
        max_size: u32,
        zstd_level: i32,
    ) -> Result<ChunkParams, ObjectError> {
        let (min, avg, max) = (min_size as usize, avg_size as usize, max_size as usize);
        if min < MINIMUM_MIN {
            return Err(ObjectError::BadParams("min_size is below 64 bytes"));
        }
        if !(AVERAGE_MIN..=AVERAGE_MAX).contains(&avg) {
            return Err(ObjectError::BadParams(
                "avg_size is outside 256 bytes to 4 MiB",
            ));
        }
        if !(min <= avg && avg <= max) {
            return Err(ObjectError::BadParams(
                "sizes must satisfy min <= avg <= max",
            ));
        }
        if max_size > MAX_OBJECT_LEN || whole_file_limit > MAX_OBJECT_LEN {
            return Err(ObjectError::BadParams(
                "max_size and whole_file_limit may not exceed 8 MiB",
            ));
        }
        if !(1..=22).contains(&zstd_level) {
            return Err(ObjectError::BadParams("zstd_level is outside 1 to 22"));
        }
        Ok(ChunkParams {
            whole_file_limit,
            min_size,
            avg_size,
            max_size,
            zstd_level,
        })
    }

    /// A file of this many bytes or fewer is one object.
    #[must_use]
    pub const fn whole_file_limit(&self) -> u32 {
        self.whole_file_limit
    }

    /// The smallest chunk `FastCDC` may cut above the limit.
    #[must_use]
    pub const fn min_size(&self) -> u32 {
        self.min_size
    }

    /// The chunk size `FastCDC` aims for.
    #[must_use]
    pub const fn avg_size(&self) -> u32 {
        self.avg_size
    }

    /// The largest chunk `FastCDC` may cut.
    #[must_use]
    pub const fn max_size(&self) -> u32 {
        self.max_size
    }

    /// The zstd level applied to every object.
    #[must_use]
    pub const fn zstd_level(&self) -> i32 {
        self.zstd_level
    }
}

/// One object after `put`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredChunk {
    /// The object's id.
    pub id: ChunkId,
    /// Its length on disk.
    pub stored_len: u64,
    /// Whether this call wrote it, or it was already present.
    pub new: bool,
}

/// One file after `put_file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    /// The objects that hold the file's bytes, in order.
    pub chunks: Vec<ChunkId>,
    /// The number of bytes read from the file.
    pub size: u64,
    /// How many objects this call wrote.
    pub new_objects: u64,
    /// How many bytes on disk those objects took.
    pub new_bytes: u64,
}

/// The object files of one store.
///
/// Every method takes `&self`, so threads that share the store write and
/// read objects at once: an object is a file that reaches its name whole
/// and is never rewritten, and two writers of the same bytes agree on it.
#[derive(Debug)]
pub struct ObjectStore {
    objects_dir: PathBuf,
    tmp_dir: PathBuf,
    params: ChunkParams,
    pending: Mutex<Pending>,
    lengths: Mutex<lengths::Lengths>,
    /// For files and objects. A node has one store, so all its jobs share
    /// these, and jobs that end together do not multiply the threads and the
    /// bytes they hold.
    pub(crate) file_helpers: Helpers,
    /// For the shard directories. A publish flushes every shard that is owed,
    /// also those a large capture writes to meanwhile, and that capture has
    /// all of `file_helpers`. One publish runs at a time.
    shard_helpers: Helpers,
}

/// What the next `flush_shards` owes, behind one lock, so an object is
/// fresh only while its shard is still owed the flush.
#[derive(Debug, Default)]
struct Pending {
    /// Shards with an entry not yet flushed.
    dirty: HashSet<u8>,
    /// Objects this process named whose shard is in `dirty`; their bytes are the ones it hashed.
    fresh: HashSet<ChunkId>,
}

impl ObjectStore {
    pub(crate) fn new(store_root: &Path, params: ChunkParams) -> ObjectStore {
        ObjectStore {
            objects_dir: store_root.join("objects"),
            tmp_dir: store_root.join("tmp"),
            params,
            pending: Mutex::new(Pending::default()),
            lengths: Mutex::default(),
            file_helpers: Helpers::new(),
            shard_helpers: Helpers::new(),
        }
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Creates `objects/`, all 256 shard directories and `tmp/`, and flushes `objects/`.
    ///
    /// No shard is ever created on the publish path, so the only directory
    /// entries publish has to flush are the ones inside the shards.
    pub(crate) fn create_dirs(&self) -> Result<(), ObjectError> {
        fs::create_dir_all(&self.objects_dir).map_err(|e| io_err(&self.objects_dir, e))?;
        for shard in 0..=u8::MAX {
            let dir = self.objects_dir.join(format!("{shard:02x}"));
            fs::create_dir_all(&dir).map_err(|e| io_err(&dir, e))?;
        }
        durable::fsync_dir(&self.objects_dir).map_err(|e| io_err(&self.objects_dir, e))?;
        fs::create_dir_all(&self.tmp_dir).map_err(|e| io_err(&self.tmp_dir, e))
    }

    /// Returns the staging directory, which only the lock holder writes and open and gc clear.
    pub(crate) fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// Returns the parameters the store was created with.
    #[must_use]
    pub fn params(&self) -> &ChunkParams {
        &self.params
    }

    /// Returns the path an object with `id` has or would have.
    pub(crate) fn object_path(&self, id: ChunkId) -> PathBuf {
        let hex = id.to_string();
        self.objects_dir.join(&hex[..2]).join(hex)
    }

    /// Returns the on-disk length of the object, or `Missing`.
    pub fn stored_len(&self, id: ChunkId) -> Result<u64, ObjectError> {
        let path = self.object_path(id);
        match fs::metadata(&path) {
            Ok(meta) => Ok(meta.len()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(ObjectError::Missing { id }),
            Err(e) => Err(io_err(&path, e)),
        }
    }

    /// Writes `bytes` as one object and returns its id; a present object is left as it is.
    ///
    /// Bytes above `MAX_OBJECT_LEN` are refused: `read` would report such an object as corrupt.
    pub fn put(&self, bytes: &[u8]) -> Result<StoredChunk, ObjectError> {
        if bytes.len() > MAX_OBJECT_LEN as usize {
            return Err(ObjectError::TooLarge { len: bytes.len() });
        }
        let id = ChunkId::of(bytes);
        let path = self.object_path(id);
        if let Ok(meta) = fs::metadata(&path) {
            return Ok(StoredChunk {
                id,
                stored_len: meta.len(),
                new: false,
            });
        }
        let compressed =
            zstd::bulk::compress(bytes, self.params.zstd_level).map_err(|e| io_err(&path, e))?;
        self.install(id, &path, &compressed)
    }

    /// Imports a peer's compressed object after bounding, decoding and
    /// hashing it here. Only a single size-bearing frame can go straight
    /// to disk. Normalize legacy encodings so file size checks on publish
    /// can still rely on the first frame's header.
    pub fn put_stored(&self, id: ChunkId, stored: &[u8]) -> Result<StoredChunk, ObjectError> {
        let bytes = Self::decode(id, stored)?;
        // A skippable frame can decode as an empty object while carrying
        // arbitrary bytes. Always encode empty content ourselves.
        if bytes.is_empty()
            || zstd::zstd_safe::get_frame_content_size(stored)
                .ok()
                .flatten()
                != Some(bytes.len() as u64)
            || zstd::zstd_safe::find_frame_compressed_size(stored) != Ok(stored.len())
            || stored.len() > zstd::zstd_safe::compress_bound(bytes.len())
        {
            return self.put(&bytes);
        }
        self.install(id, &self.object_path(id), stored)
    }

    /// Imports the small ones of a peer's objects as `put_stored` does, on a
    /// few threads where each one waits for the device. The caller imports
    /// every object that is `None` here.
    pub fn put_stored_ahead(&self, objects: &[(ChunkId, Vec<u8>)]) -> Vec<Option<StoredChunk>> {
        let small = |stored: &[u8]| {
            let len = zstd::zstd_safe::get_frame_content_size(stored);
            matches!(len, Ok(Some(len)) if len <= ahead::SMALL)
        };
        let ready = ahead(&self.file_helpers, objects, |(id, stored)| {
            if small(stored) {
                self.put_stored(*id, stored).ok().map(Some)
            } else {
                Some(None)
            }
        });
        ready.into_iter().map(Option::flatten).collect()
    }

    fn install(
        &self,
        id: ChunkId,
        path: &Path,
        compressed: &[u8],
    ) -> Result<StoredChunk, ObjectError> {
        let published = durable::publish_noclobber(&self.tmp_dir, path, compressed)
            .map_err(|e| io_err(path, e))?;
        {
            // Marked and made fresh at once, so a flush that takes the
            // shard takes the object with it.
            let mut pending = self.pending();
            pending.dirty.insert(shard_of(id));
            if published == Published::New {
                pending.fresh.insert(id);
            }
        }
        Ok(StoredChunk {
            id,
            stored_len: match published {
                Published::New => compressed.len() as u64,
                Published::Existed => self.stored_len(id)?,
            },
            new: published == Published::New,
        })
    }

    /// Writes `bytes` as one object or, above the whole-file limit, as `FastCDC` chunks.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<StoredFile, ObjectError> {
        let mut file = StoredFile {
            chunks: Vec::new(),
            size: bytes.len() as u64,
            new_objects: 0,
            new_bytes: 0,
        };
        if file.size <= u64::from(self.params.whole_file_limit) {
            file.record(self.put(bytes)?);
            return Ok(file);
        }
        let p = &self.params;
        for chunk in FastCDC::new(
            bytes,
            p.min_size as usize,
            p.avg_size as usize,
            p.max_size as usize,
        ) {
            file.record(self.put(&bytes[chunk.offset..chunk.offset + chunk.length])?);
        }
        Ok(file)
    }

    /// Reads the regular file at `path` into objects by the same rule as `put_bytes`.
    ///
    /// A symlink, FIFO, socket or device at `path` is refused, not followed or read.
    pub fn put_file(&self, path: &Path) -> Result<StoredFile, ObjectError> {
        let file = open_regular(path)
            .map_err(|e| io_err(path, e))?
            .ok_or_else(|| ObjectError::NotRegular {
                path: path.to_owned(),
            })?;
        self.put_reader(file, path)
    }

    /// Reads `reader` to its end into objects by the same rule as `put_bytes`.
    ///
    /// At most `whole_file_limit + 1` bytes are held at once: a reader that
    /// turns out longer, including a file that grew after it was measured,
    /// goes through the streaming chunker from the bytes already read on.
    /// `size` is the number of bytes read. `path` names the source in errors.
    pub fn put_reader(
        &self,
        mut reader: impl Read,
        path: &Path,
    ) -> Result<StoredFile, ObjectError> {
        let limit = u64::from(self.params.whole_file_limit);
        let mut head = Vec::new();
        (&mut reader)
            .take(limit + 1)
            .read_to_end(&mut head)
            .map_err(|e| io_err(path, e))?;
        if head.len() as u64 <= limit {
            return self.put_bytes(&head);
        }
        let reader = BufReader::with_capacity(1 << 20, io::Cursor::new(head).chain(reader));
        let p = &self.params;
        let mut file = StoredFile {
            chunks: Vec::new(),
            size: 0,
            new_objects: 0,
            new_bytes: 0,
        };
        for chunk in StreamCDC::new(
            reader,
            p.min_size as usize,
            p.avg_size as usize,
            p.max_size as usize,
        ) {
            let chunk = chunk.map_err(|e| io_err(path, io::Error::other(e)))?;
            file.size += chunk.length as u64;
            file.record(self.put(&chunk.data)?);
        }
        Ok(file)
    }

    /// Returns the length an object decompresses to, read from its frame header.
    ///
    /// The header is not checked against the bytes here; `read` does that.
    /// A header that records no length, or one above `MAX_OBJECT_LEN`, is corrupt.
    pub(crate) fn content_len(&self, id: ChunkId) -> Result<u64, ObjectError> {
        /// `ZSTD_FRAMEHEADERSIZE_MAX`: no frame header is longer.
        const FRAME_HEADER_MAX: u64 = 18;
        let path = self.object_path(id);
        let file = match open_regular(&path) {
            Ok(Some(file)) => file,
            Ok(None) => return Err(ObjectError::Corrupt { id }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ObjectError::Missing { id });
            }
            Err(e) => return Err(io_err(&path, e)),
        };
        let mut head = Vec::new();
        file.take(FRAME_HEADER_MAX)
            .read_to_end(&mut head)
            .map_err(|e| io_err(&path, e))?;
        match zstd::zstd_safe::get_frame_content_size(&head) {
            Ok(Some(len)) if len <= u64::from(MAX_OBJECT_LEN) => Ok(len),
            _ => Err(ObjectError::Corrupt { id }),
        }
    }

    /// Reads and verifies one object.
    ///
    /// No frame of `MAX_OBJECT_LEN` bytes compresses to more than zstd's
    /// compression bound for that length, so a longer file is corrupt and is
    /// refused before it is loaded: a grown file never decides the size of
    /// the buffer.
    pub fn read(&self, id: ChunkId) -> Result<Vec<u8>, ObjectError> {
        Self::decode(id, &self.read_stored(id)?)
    }

    fn decode(id: ChunkId, stored: &[u8]) -> Result<Vec<u8>, ObjectError> {
        let bound = MAX_OBJECT_LEN as usize;
        if stored.len() > zstd::zstd_safe::compress_bound(bound) {
            return Err(ObjectError::Corrupt { id });
        }
        let capacity = match zstd::zstd_safe::get_frame_content_size(stored) {
            Ok(Some(n)) if usize::try_from(n).is_ok_and(|n| n <= bound) => {
                usize::try_from(n).unwrap_or(bound)
            }
            Ok(None) => bound,
            _ => return Err(ObjectError::Corrupt { id }),
        };
        let bytes =
            zstd::bulk::decompress(stored, capacity).map_err(|_| ObjectError::Corrupt { id })?;
        if ChunkId::of(&bytes) != id {
            return Err(ObjectError::Corrupt { id });
        }
        Ok(bytes)
    }

    /// Returns a bounded frame without decoding it. The receiver checks
    /// the hash. Bound the open file even if its length changes mid-read.
    pub fn read_stored(&self, id: ChunkId) -> Result<Vec<u8>, ObjectError> {
        let path = self.object_path(id);
        let bound = zstd::zstd_safe::compress_bound(MAX_OBJECT_LEN as usize);
        let (file, len) = match open_regular_with_len(&path) {
            Ok(Some(file)) => file,
            Ok(None) => return Err(ObjectError::Corrupt { id }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ObjectError::Missing { id });
            }
            Err(e) => return Err(io_err(&path, e)),
        };
        if len > bound as u64 {
            return Err(ObjectError::Corrupt { id });
        }
        let mut compressed = Vec::with_capacity(usize::try_from(len).unwrap_or(bound));
        file.take(bound as u64 + 1)
            .read_to_end(&mut compressed)
            .map_err(|e| io_err(&path, e))?;
        if compressed.len() > bound {
            return Err(ObjectError::Corrupt { id });
        }
        Ok(compressed)
    }

    /// True when this process named the object and its shard is still owed a flush.
    ///
    /// Such an object holds the bytes `put` hashed, and the next flush
    /// covers its shard. Any other object without a catalog row may have
    /// been named by a process that died before its flush.
    pub(crate) fn is_fresh(&self, id: ChunkId) -> bool {
        self.pending().fresh.contains(&id)
    }

    /// Records that the shard holding `id` has an entry the next `flush_shards` must flush.
    ///
    /// `put` calls it for an object it wrote. Publish also calls it for an
    /// object that was already on disk but has no catalog row yet: that
    /// file may have been named by a process that was killed before its
    /// flush, and only a catalog row proves a shard was flushed after it.
    pub(crate) fn mark_dirty(&self, id: ChunkId) {
        self.pending().dirty.insert(shard_of(id));
    }

    /// Flushes every shard directory marked dirty since the last call.
    ///
    /// It takes the owed shards and the fresh objects together, so an
    /// object `put` on another thread meanwhile stays fresh and owed to
    /// the next flush. The store runs one flush at a time.
    pub(crate) fn flush_shards(&self) -> Result<(), ObjectError> {
        self.flush_shards_with(durable::fsync_dir_plain, durable::fsync_dir)
    }

    /// `plain` runs for every owed shard. On macOS that does not make the names
    /// durable, so one `full` flush after the last shard does it for all of
    /// them. Until then none is, so a failure leaves all of them owed.
    fn flush_shards_with(
        &self,
        plain: impl Fn(&Path) -> io::Result<()> + Sync,
        full: impl Fn(&Path) -> io::Result<()>,
    ) -> Result<(), ObjectError> {
        let taken = std::mem::take(&mut *self.pending());
        let shards: Vec<u8> = taken.dirty.iter().copied().collect();
        let shard_dir = |shard: u8| self.objects_dir.join(format!("{shard:02x}"));
        let mut flushed = self
            .flush_each(&shards, |shard| plain(&shard_dir(shard)))
            .map_err(|(index, e)| io_err(&shard_dir(shards[index]), e));
        if flushed.is_ok() && cfg!(target_vendor = "apple") && !shards.is_empty() {
            flushed = full(&self.objects_dir).map_err(|e| io_err(&self.objects_dir, e));
        }
        if flushed.is_err() {
            // The shards stay owed a flush, and the objects taken stay fresh.
            let mut pending = self.pending();
            pending.dirty.extend(taken.dirty);
            pending.fresh.extend(taken.fresh);
        }
        flushed
    }

    /// Flushes each shard once, and names the first one that failed.
    ///
    /// A flush that failed is not tried again here: Linux reports a lost write
    /// once, so the next flush of the same directory can succeed without it.
    fn flush_each(
        &self,
        shards: &[u8],
        flush: impl Fn(u8) -> io::Result<()> + Sync,
    ) -> Result<(), (usize, io::Error)> {
        let flushed = ahead(&self.shard_helpers, shards, |shard| Some(flush(*shard)));
        for (index, (shard, flushed)) in shards.iter().zip(flushed).enumerate() {
            (flushed.unwrap_or_else(|| flush(*shard))).map_err(|e| (index, e))?;
        }
        Ok(())
    }

    /// Removes an object file; a missing file is not an error.
    pub(crate) fn remove(&self, id: ChunkId) -> Result<(), ObjectError> {
        let path = self.object_path(id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(&path, e)),
        }
    }

    /// Removes every file under `tmp/` and returns how many.
    pub(crate) fn clear_tmp(&self) -> Result<u64, ObjectError> {
        let mut removed = 0;
        for entry in fs::read_dir(&self.tmp_dir).map_err(|e| io_err(&self.tmp_dir, e))? {
            let entry = entry.map_err(|e| io_err(&self.tmp_dir, e))?;
            fs::remove_file(entry.path()).map_err(|e| io_err(&entry.path(), e))?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Lists every object file with its modification time.
    pub(crate) fn scan(&self) -> Result<Vec<(ChunkId, SystemTime)>, ObjectError> {
        let mut found = Vec::new();
        for shard in fs::read_dir(&self.objects_dir).map_err(|e| io_err(&self.objects_dir, e))? {
            let shard = shard.map_err(|e| io_err(&self.objects_dir, e))?.path();
            if !shard.is_dir() {
                continue;
            }
            for entry in fs::read_dir(&shard).map_err(|e| io_err(&shard, e))? {
                let entry = entry.map_err(|e| io_err(&shard, e))?;
                let name = entry.file_name();
                let Some(id) = name.to_str().and_then(|s| s.parse::<ChunkId>().ok()) else {
                    tracing::warn!(path = %entry.path().display(), "not an object name; left alone");
                    continue;
                };
                let meta = entry.metadata().map_err(|e| io_err(&entry.path(), e))?;
                let mtime = meta.modified().map_err(|e| io_err(&entry.path(), e))?;
                found.push((id, mtime));
            }
        }
        Ok(found)
    }
}

/// The shard directory an object's name is in: its first byte.
fn shard_of(id: ChunkId) -> u8 {
    id.to_bytes()[0]
}

impl StoredFile {
    fn record(&mut self, chunk: StoredChunk) {
        self.chunks.push(chunk.id);
        if chunk.new {
            self.new_objects += 1;
            self.new_bytes += chunk.stored_len;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn a_failed_flush_leaves_every_shard_owed() {
        let store = ObjectStore::new(Path::new("store"), ChunkParams::DEFAULT);
        let ids = [b"a", b"b", b"c"].map(|bytes| ChunkId::of(bytes));
        for id in ids {
            store.mark_dirty(id);
        }
        store.pending().fresh.extend(ids);
        let calls = Mutex::new(0);
        let last_fails = |_: &Path| {
            let mut calls = calls.lock().unwrap();
            *calls += 1;
            if *calls == 3 {
                return Err(io::Error::other("lost"));
            }
            Ok(())
        };
        assert!(store.flush_shards_with(last_fails, |_| Ok(())).is_err());
        assert_eq!(store.pending().dirty, ids.map(shard_of).into());
        assert_eq!(store.pending().fresh, ids.into());
    }

    /// The shards' names are not durable until the full flush.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn one_full_flush_follows_the_last_shard_and_its_failure_counts() {
        let store = ObjectStore::new(Path::new("store"), ChunkParams::DEFAULT);
        let ids = [b"a", b"b", b"c"].map(|bytes| ChunkId::of(bytes));
        for id in ids {
            store.mark_dirty(id);
        }
        let log = Mutex::new(Vec::new());
        let shard = |_: &Path| {
            log.lock().unwrap().push("shard");
            Ok(())
        };
        let full = |_: &Path| {
            log.lock().unwrap().push("full");
            Err(io::Error::other("lost"))
        };
        assert!(store.flush_shards_with(shard, full).is_err());
        assert_eq!(*log.lock().unwrap(), ["shard", "shard", "shard", "full"]);
        assert_eq!(store.pending().dirty, ids.map(shard_of).into());
        store.flush_shards_with(|_| Ok(()), |_| Ok(())).unwrap();
        assert!(store.pending().dirty.is_empty());
    }

    /// Two threads store the same bytes: both found no object, and both install it.
    #[test]
    fn an_object_two_threads_store_at_once_is_new_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(dir.path(), ChunkParams::DEFAULT);
        let id = ChunkId::of(b"same");
        fs::create_dir(&store.tmp_dir).unwrap();
        fs::create_dir_all(store.object_path(id).parent().unwrap()).unwrap();
        let stored = zstd::bulk::compress(b"same", 3).unwrap();
        let install = || store.install(id, &store.object_path(id), &stored).unwrap();
        assert_eq!((install().new, install().new), (true, false));
    }

    /// Linux reports a lost write once: a second flush of the shard succeeds.
    #[test]
    fn a_shard_flush_that_failed_once_fails_the_publish() {
        let shards: Vec<u8> = (0..=255).collect();
        let flushed = Mutex::new(vec![0; 256]);
        let store = ObjectStore::new(Path::new("unused"), ChunkParams::DEFAULT);
        let result = store.flush_each(&shards, |shard| {
            let mut flushed = flushed.lock().unwrap();
            flushed[usize::from(shard)] += 1;
            if matches!(shard, 7 | 200) && flushed[usize::from(shard)] == 1 {
                return Err(io::Error::other(format!("shard {shard}")));
            }
            Ok(())
        });
        let (index, e) = result.unwrap_err();
        assert_eq!((index, e.to_string()), (7, "shard 7".to_owned()));
        let flushed = flushed.into_inner().unwrap();
        assert_eq!(flushed[..=7], [1; 8]);
        assert!(flushed.iter().all(|count| *count <= 1));
    }

    /// A small publish beside a large capture flushes the shards of both.
    #[cfg(target_os = "linux")]
    #[test]
    fn shards_are_flushed_together_while_a_capture_has_every_file_helper() {
        let store = ObjectStore::new(Path::new("unused"), ChunkParams::DEFAULT);
        let _capture = store.file_helpers.take(usize::MAX);
        let (waiting, both_here) = (Mutex::new(0), std::sync::Condvar::new());
        let result = store.flush_each(&[1, 2], |_| {
            let mut count = waiting.lock().unwrap();
            *count += 1;
            both_here.notify_all();
            let limit = std::time::Duration::from_secs(20);
            let waited = both_here.wait_timeout_while(count, limit, |count| *count < 2);
            if waited.unwrap().1.timed_out() {
                return Err(io::Error::other("one after another"));
            }
            Ok(())
        });
        assert!(result.is_ok());
    }

    #[test]
    fn a_failed_publish_owes_the_flush_and_the_next_one_pays_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::new(dir.path(), ChunkParams::DEFAULT);
        store.create_dirs().unwrap();
        let ids: Vec<ChunkId> = (0..40_u8)
            .map(|i| store.put_bytes(&[i; 9]).unwrap().chunks[0])
            .collect();
        let last = ids.iter().max().unwrap();
        let shard = dir
            .path()
            .join("objects")
            .join(format!("{:02x}", shard_of(*last)));
        let aside = dir.path().join("aside");
        fs::rename(&shard, &aside).unwrap();
        assert!(store.flush_shards().is_err());
        assert!(store.pending().dirty.contains(&shard_of(*last)));
        assert!(ids.iter().all(|id| store.is_fresh(*id)));
        fs::rename(&aside, &shard).unwrap();
        store.flush_shards().unwrap();
        assert!(store.pending().dirty.is_empty());
        assert!(!store.is_fresh(*last));
    }
}
