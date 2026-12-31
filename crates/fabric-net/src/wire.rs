//! The message vocabulary (ADR 0005), defined once.
//!
//! Invariant: every per-job message carries the fencing token, job id and
//! epoch, in one place, the envelope, so a receiver runs the ADR 0003 check
//! before it reads the body. On the wire the answers to all per-job
//! messages share one flat `JobResponse`; above it each request has its own
//! answer type inside `Fenced`, so an answer of a kind the request does not
//! take is refused when it is parsed, not left to every caller. Nothing of unbounded size is a control
//! message: a record is at most `MAX_RECORD_LEN` bytes and records travel
//! in pages of at most `MAX_RECORD_PAGE` bytes, manifests travel as
//! chunks listed by at most `MAX_MANIFEST_CHUNKS` ids, and one chunk batch
//! names at most `MAX_CHUNK_BATCH` ids. Every
//! bound is enforced when bytes are parsed, not after, so the largest
//! message fits the control frame of the `frame` module.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use fabric_core::harness::HarnessKind;
use fabric_core::id::{ChunkId, Epoch, JobId, MoveId, NodeId, RecordHash, SnapshotId};
use fabric_core::lease::FencingToken;
use fabric_core::ledger::MAX_RECORD_LEN;
use fabric_core::managed::backup::{BackupAnswer, BackupAsk};
use fabric_core::managed::launch::{
    GrantToken, Heartbeat, HeartbeatAnswer, InstructAnswer, Instruction, LaunchAnswer,
    LaunchRequest, MAX_HEARTBEAT_ATTEMPTS, MAX_TASK_LAUNCHES, Report, ReportAnswer,
};
use fabric_core::managed::{FenceVerdict, Succession};
use fabric_core::moves::MoveOffer;
use fabric_core::path::AbsPath;
use fabric_core::snapshot::{MAX_CHUNK_LEN, MAX_MANIFEST_LEN};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

/// The protocol version both sides must speak; a mismatch ends the session at `Hello`.
///
/// 4 added `RequestBody::FactsFor` (issue #16): a node of version 3 would
/// not know it, so the two refuse each other at `Hello` instead of one
/// failing a push's preflight midway. Before version 4 was released,
/// `FactsFor` also came to name the tools to measure (item 19 of the A/B
/// lab), so a preflight measures only what the job reads.
///
/// 5 added `RequestBody::ManagedJob` with `JobResponse::GrantRefused`,
/// and the fence's verdict in `HeartbeatAnswer` (ADR 0028): a managed
/// job's runner presents its grant with every covered write and learns
/// from each heartbeat answer whether its grant still stands, and a node
/// of version 4 knows neither. The launch path messages (`Launch`,
/// `Instruct`, `Report`, `Heartbeat`) were never released under 4, and
/// `Heartbeat::running` (a restarted node's presentation is not presence)
/// was added before 5 was released.
///
/// 6 added the managing machine to `Launch` (`LaunchRequest::managed_by`)
/// and `RequestBody::Managers` (ADR 0037): a node refuses a launch from a
/// machine that no longer manages the jobs, and a node of version 5 could
/// not, so the two do not work together.
pub const PROTOCOL_VERSION: u16 = 6;

/// The most lists of jobs one `Managers` message names the manager of.
pub const MAX_MANAGERS: usize = 64;

/// The most chunk ids one `WantChunks` request may name.
pub const MAX_CHUNK_BATCH: usize = 256;

/// The bytes one chunk id takes on the wire: its 32 raw bytes, no prefix.
const CHUNK_ID_LEN: usize = 32;

/// The most chunks a manifest may list: as many ids as fit one control frame beside the envelope.
pub const MAX_MANIFEST_CHUNKS: usize =
    (crate::frame::MAX_CONTROL_FRAME - crate::frame::ENVELOPE_ALLOWANCE) / CHUNK_ID_LEN;

/// The longest fabric version string in a `Hello`.
pub const MAX_VERSION_LEN: usize = 64;

/// The longest text a `Fault` may carry.
pub const MAX_FAULT_TEXT: usize = 256;

/// The most bytes the length prefix of one record takes on the wire: a
/// varint of a length up to `MAX_RECORD_LEN`.
const RECORD_PREFIX: usize = 3;

/// The most facts one `Facts` answer carries.
pub const MAX_FACTS: usize = 64;

/// The most bytes in a fact's name.
pub const MAX_FACT_NAME: usize = 64;

/// The most bytes in a fact's value; `rustc -vV` is about 300.
pub const MAX_FACT_VALUE: usize = 4096;

/// The most tools one `FactsFor` names.
pub const MAX_TOOLS: usize = 32;

/// The most bytes one facade message takes (docs/facade-protocol.md, Transport).
pub const MAX_FACADE_MESSAGE: usize = 1 << 20;

/// The most bytes one facade answer takes.
pub const MAX_FACADE_ANSWER: usize = 16 << 20;

/// The most harnesses one advert lists.
pub const MAX_ADVERT_HARNESSES: usize = 16;

/// The most secret names one `Advertise` asks about, `JobPolicy`'s bound.
pub const MAX_SECRET_NAMES: usize = 32;

/// The most bytes in a secret name, `SecretName`'s bound.
pub const MAX_SECRET_NAME: usize = 64;

/// The most bytes in a platform's `os` or `arch`.
pub const MAX_PLATFORM_TEXT: usize = 64;

/// The most a page of records may cost, counting each record as its length
/// plus `RECORD_PREFIX`: one record of the largest size, or many small ones.
pub const MAX_RECORD_PAGE: usize = MAX_RECORD_LEN + RECORD_PREFIX;

/// Why bytes were not a message, or a value was not valid on the wire.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// The bytes are not an encoding of the type, or the value cannot be encoded.
    #[error("malformed message: {0}")]
    Malformed(#[source] postcard::Error),
    /// A list or a byte string is longer than its bound.
    #[error("{count} items, above the {max} bound")]
    TooMany {
        /// How many there are.
        count: usize,
        /// The most allowed.
        max: usize,
    },
    /// Bytes follow the encoded value.
    #[error("{0} bytes follow the message")]
    Trailing(usize),
    /// A chunk batch is empty or names more than `MAX_CHUNK_BATCH` ids.
    #[error("a chunk batch names 1 to {MAX_CHUNK_BATCH} ids, not {0}")]
    BatchSize(usize),
    /// A chunk batch names one id twice.
    #[error("a chunk batch names {0} twice")]
    DuplicateChunk(ChunkId),
    /// A text field exceeds its cap.
    #[error("text of {len} bytes exceeds the cap of {max}")]
    TextTooLong {
        /// The length found.
        len: usize,
        /// The cap in force.
        max: usize,
    },
    /// A record is empty or longer than `MAX_RECORD_LEN`.
    #[error("a record is 1 to {MAX_RECORD_LEN} bytes, not {0}")]
    RecordSize(usize),
    /// The records do not fit one page of `MAX_RECORD_PAGE`.
    #[error("the records do not fit a page of {MAX_RECORD_PAGE} bytes")]
    PageFull,
    /// A page holds no record.
    #[error("a page holds at least one record")]
    EmptyPage,
    /// A manifest is empty or longer than a reader decodes.
    #[error("a manifest is 1 to {MAX_MANIFEST_LEN} bytes, not {0}")]
    ManifestSize(u64),
    /// A fact list is longer than `MAX_FACTS`.
    #[error("a fact list holds at most {MAX_FACTS} facts, not {0}")]
    FactCount(usize),
    /// A fact list is not strictly sorted by name.
    #[error("fact {0} is out of order or repeated")]
    FactOrder(String),
    /// A tool list is longer than `MAX_TOOLS`.
    #[error("a tool list holds at most {MAX_TOOLS} tools, not {0}")]
    ToolCount(usize),
    /// A tool list is not strictly sorted by name.
    #[error("tool {0} is out of order or repeated")]
    ToolOrder(String),
    /// A manifest lists more chunks than one control frame holds.
    #[error("a manifest lists at most {MAX_MANIFEST_CHUNKS} chunks, not {0}")]
    ManifestTooManyChunks(usize),
    /// A manifest's chunk count cannot make its length.
    #[error("a manifest of {len} bytes cannot be {count} chunks")]
    ManifestChunkCount {
        /// The manifest's length.
        len: u64,
        /// The chunk count given.
        count: usize,
    },
}

/// Encodes a message as postcard bytes.
pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, WireError> {
    postcard::to_stdvec(value).map_err(WireError::Malformed)
}

/// Decodes exactly one message that occupies all of `bytes`.
pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    let (value, rest) = postcard::take_from_bytes::<T>(bytes).map_err(WireError::Malformed)?;
    if !rest.is_empty() {
        return Err(WireError::Trailing(rest.len()));
    }
    Ok(value)
}

/// A short text with a byte cap enforced on parse and on decode.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BoundedText<const MAX: usize>(String);

impl<const MAX: usize> BoundedText<MAX> {
    /// Wraps `text` if it is at most `MAX` bytes.
    pub fn new(text: impl Into<String>) -> Result<Self, WireError> {
        let text = text.into();
        if text.len() > MAX {
            return Err(WireError::TextTooLong {
                len: text.len(),
                max: MAX,
            });
        }
        Ok(Self(text))
    }

    /// Wraps `text`, cutting it at a character boundary to fit `MAX` bytes.
    #[must_use]
    pub fn truncated(text: &str) -> Self {
        let mut end = text.len().min(MAX);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Self(text[..end].to_owned())
    }

    /// Returns the text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for BoundedText<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(text).map_err(serde::de::Error::custom)
    }
}

impl<const MAX: usize> fmt::Debug for BoundedText<MAX> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl<const MAX: usize> fmt::Display for BoundedText<MAX> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The version string of the software behind a `Hello`.
pub type VersionText = BoundedText<MAX_VERSION_LEN>;

/// A secret's name in an `Advertise` and its answer: `[A-Z0-9_]{1,64}` as
/// the policy writes it; the node that resolves it parses it again.
pub type SecretNameText = BoundedText<MAX_SECRET_NAME>;

/// A platform's `os` or `arch` in an advert.
pub type PlatformText = BoundedText<MAX_PLATFORM_TEXT>;

/// A list with a cap on its length enforced on parse and on decode.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundedList<T, const MAX: usize>(Vec<T>);

impl<T, const MAX: usize> BoundedList<T, MAX> {
    /// Wraps `items` if there are at most `MAX`.
    pub fn new(items: Vec<T>) -> Result<Self, WireError> {
        if items.len() > MAX {
            return Err(WireError::TooMany {
                count: items.len(),
                max: MAX,
            });
        }
        Ok(Self(items))
    }

    /// The items.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        &self.0
    }

    /// The items, owned.
    #[must_use]
    pub fn into_inner(self) -> Vec<T> {
        self.0
    }
}

impl<T, const MAX: usize> Default for BoundedList<T, MAX> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for BoundedList<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Vec::<T>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl<T: fmt::Debug, const MAX: usize> fmt::Debug for BoundedList<T, MAX> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// The bytes of one facade message or answer (ADR 0027): JSON the node
/// link carries without reading, bounded on parse and on decode. Debug
/// prints the length alone, since a message carries a bearer.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct FacadeBytes<const MAX: usize>(Vec<u8>);

impl<const MAX: usize> FacadeBytes<MAX> {
    /// Wraps `bytes` if there are at most `MAX`.
    pub fn new(bytes: Vec<u8>) -> Result<Self, WireError> {
        if bytes.len() > MAX {
            return Err(WireError::TooMany {
                count: bytes.len(),
                max: MAX,
            });
        }
        Ok(Self(bytes))
    }

    /// The bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The bytes, owned.
    #[must_use]
    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for FacadeBytes<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Vec::<u8>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl<const MAX: usize> fmt::Debug for FacadeBytes<MAX> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FacadeBytes({} bytes)", self.0.len())
    }
}

/// One facade message from a client, at most `MAX_FACADE_MESSAGE` bytes.
pub type FacadeMessage = FacadeBytes<MAX_FACADE_MESSAGE>;

/// One facade answer from the authority, at most `MAX_FACADE_ANSWER` bytes.
pub type FacadeAnswer = FacadeBytes<MAX_FACADE_ANSWER>;

/// What a node advertises for one job's placement (ADR 0026): what
/// `NodeAdvert` holds in `fabric-core`, in bounded wire forms, and the
/// secrets of the job it cannot resolve. A version travels as its text;
/// the asking node parses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvertWire {
    /// The node.
    pub node: NodeId,
    /// Its operating system, as the facts name it.
    pub os: PlatformText,
    /// Its architecture, as the facts name it.
    pub arch: PlatformText,
    /// Each harness it has, with its version.
    pub harnesses: BoundedList<(HarnessKind, VersionText), MAX_ADVERT_HARNESSES>,
    /// The user's home on it.
    pub home: AbsPath,
    /// The job's root as it would be on it.
    pub root: AbsPath,
    /// The 1-minute load average in thousandths.
    pub load_1m_milli: u32,
    /// The free bytes of the store's volume.
    pub free_disk_bytes: u64,
    /// Whether its store holds the job's bundle chain.
    pub bundle_chain: bool,
    /// Whether it holds the job's workspace.
    pub workspace: bool,
    /// When it measured these, Unix milliseconds on its clock.
    pub measured_at_ms: u64,
    /// The secrets asked about that it cannot resolve now.
    pub secrets_unresolved: BoundedList<SecretNameText, MAX_SECRET_NAMES>,
}

/// The text a `Fault` carries.
pub type FaultText = BoundedText<MAX_FAULT_TEXT>;

/// The name of one fact a node reports, such as `node.version`.
pub type FactName = BoundedText<MAX_FACT_NAME>;

/// The value of one fact, the tool's own output kept whole.
pub type FactValue = BoundedText<MAX_FACT_VALUE>;

/// What a node measured about itself for `fabric doctor` (ADR 0008): at
/// most `MAX_FACTS` facts, strictly sorted by name, so one name has one value.
///
/// A fact the node could not measure is absent, never an empty string, so
/// "not installed" and "installed and printed nothing" stay different.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Facts(Vec<(FactName, FactValue)>);

impl Facts {
    /// Wraps `facts` if there are at most `MAX_FACTS` and the names are strictly sorted.
    pub fn new(facts: Vec<(FactName, FactValue)>) -> Result<Self, WireError> {
        if facts.len() > MAX_FACTS {
            return Err(WireError::FactCount(facts.len()));
        }
        if let Some(pair) = facts.windows(2).find(|pair| pair[0].0 >= pair[1].0) {
            return Err(WireError::FactOrder(pair[1].0.as_str().to_owned()));
        }
        Ok(Self(facts))
    }

    /// Sorts `facts` by name, keeps the first value of a name given twice
    /// and the first `MAX_FACTS` names, so it cannot fail. A caller with
    /// more facts than an answer holds chooses what to leave out before,
    /// and says so in a fact of its own, as a node's facts do (M2-26).
    #[must_use]
    pub fn clamped(mut facts: Vec<(FactName, FactValue)>) -> Self {
        facts.sort_by(|a, b| a.0.cmp(&b.0));
        facts.dedup_by(|later, first| later.0 == first.0);
        facts.truncate(MAX_FACTS);
        Self(facts)
    }

    /// Returns the value of `name`, if the node measured it.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .binary_search_by(|(key, _)| key.as_str().cmp(name))
            .ok()
            .map(|i| self.0[i].1.as_str())
    }

    /// Returns every fact, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

impl<'de> Deserialize<'de> for Facts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let facts = Vec::<(FactName, FactValue)>::deserialize(deserializer)?;
        Self::new(facts).map_err(serde::de::Error::custom)
    }
}

/// The name of a tool whose facts a node measures, such as `node`.
pub type ToolName = BoundedText<MAX_FACT_NAME>;

/// The tools a `FactsFor` asks the peer to measure: at most `MAX_TOOLS`,
/// strictly sorted by name, so one tool is named once. The names are the
/// node's own (`fabricd::facts::Tool`); a node that does not know one
/// measures every tool, more than was asked and never less.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Tools(Vec<ToolName>);

impl Tools {
    /// Wraps `tools` if there are at most `MAX_TOOLS` and the names are strictly sorted.
    pub fn new(tools: Vec<ToolName>) -> Result<Self, WireError> {
        if tools.len() > MAX_TOOLS {
            return Err(WireError::ToolCount(tools.len()));
        }
        if let Some(pair) = tools.windows(2).find(|pair| pair[0] >= pair[1]) {
            return Err(WireError::ToolOrder(pair[1].as_str().to_owned()));
        }
        Ok(Self(tools))
    }

    /// Every tool named, sorted.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(BoundedText::as_str)
    }
}

impl<'de> Deserialize<'de> for Tools {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tools = Vec::<ToolName>::deserialize(deserializer)?;
        Self::new(tools).map_err(serde::de::Error::custom)
    }
}

/// The first message in both directions on a new connection; it carries no job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The sender's node id; the receiver checks it against the handshake.
    pub node: NodeId,
    /// The protocol version the sender speaks.
    pub protocol_version: u16,
    /// The sender's software version, for logs and `fabric doctor`.
    pub fabric_version: VersionText,
    /// The sender's wall clock in milliseconds since the Unix epoch, to report skew.
    pub clock_ms: u64,
}

/// This node's wall clock in milliseconds since the Unix epoch; zero before 1970.
pub(crate) fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The number of a request within one session; the response repeats it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(pub u64);

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// One request: its number, the time the caller still allows, and the body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The request number.
    pub id: RequestId,
    /// Milliseconds the caller will wait; the callee stops work past it.
    pub budget_ms: u32,
    /// What is asked.
    pub body: RequestBody,
}

impl Request {
    /// The request's payload as a control frame carries it: refused past
    /// a list bound or past `MAX_CONTROL_FRAME` bytes.
    pub fn to_control_payload(&self) -> Result<Vec<u8>, WireError> {
        self.body.check_bounds()?;
        let bytes = encode(self)?;
        if bytes.len() > crate::frame::MAX_CONTROL_FRAME {
            return Err(WireError::TooMany {
                count: bytes.len(),
                max: crate::frame::MAX_CONTROL_FRAME,
            });
        }
        Ok(bytes)
    }

    /// Reads one request from a control frame's payload, as a serving
    /// session does: the decode, then the list bounds.
    pub fn from_control_payload(bytes: &[u8]) -> Result<Request, WireError> {
        let request: Request = decode(bytes)?;
        request.body.check_bounds()?;
        Ok(request)
    }
}

/// A list of 1 to `MAX_CHUNK_BATCH` distinct chunk ids.
///
/// Each id is asked once, so the receiver can treat a second copy of a
/// chunk as a protocol error and the missing set stays exact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ChunkBatch(Vec<ChunkId>);

impl ChunkBatch {
    /// Wraps `ids` if the count is within bounds and no id repeats.
    pub fn new(ids: Vec<ChunkId>) -> Result<Self, WireError> {
        if ids.is_empty() || ids.len() > MAX_CHUNK_BATCH {
            return Err(WireError::BatchSize(ids.len()));
        }
        let mut seen = std::collections::BTreeSet::new();
        if let Some(twice) = ids.iter().find(|id| !seen.insert(**id)) {
            return Err(WireError::DuplicateChunk(*twice));
        }
        Ok(Self(ids))
    }

    /// Returns the ids.
    #[must_use]
    pub fn ids(&self) -> &[ChunkId] {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ChunkBatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let ids = Vec::<ChunkId>::deserialize(deserializer)?;
        Self::new(ids).map_err(serde::de::Error::custom)
    }
}

/// The exact bytes of one ledger record: 1 to `MAX_RECORD_LEN` bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RecordBytes(Vec<u8>);

impl RecordBytes {
    /// Wraps `bytes` if their length is within the ledger's bound.
    pub fn new(bytes: Vec<u8>) -> Result<Self, WireError> {
        if bytes.is_empty() || bytes.len() > MAX_RECORD_LEN {
            return Err(WireError::RecordSize(bytes.len()));
        }
        Ok(Self(bytes))
    }

    /// Returns the bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns the bytes, consuming the wrapper.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// What the record counts against a page.
    fn cost(&self) -> usize {
        self.0.len() + RECORD_PREFIX
    }
}

impl<'de> Deserialize<'de> for RecordBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Vec::<u8>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// One or more records in chain order that fit one control frame: their cost is at most `MAX_RECORD_PAGE`.
///
/// A sender starts a page with its first record, fills it with `push`
/// until it refuses, sends it, and goes on with a new page, so a long
/// ledger crosses the wire in pieces. A page is never empty, so an
/// `Append` always carries a record and a `Pulled::More` always has a last
/// record to pull after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordPage {
    records: Vec<RecordBytes>,
    cost: usize,
}

impl RecordPage {
    /// Starts a page with `first`; any one record fits a page.
    #[must_use]
    pub fn new(first: RecordBytes) -> Self {
        Self {
            cost: first.cost(),
            records: vec![first],
        }
    }

    /// Adds `record` at the end, or hands it back when the page has no room for it.
    pub fn push(&mut self, record: RecordBytes) -> Result<(), RecordBytes> {
        let cost = self.cost + record.cost();
        if cost > MAX_RECORD_PAGE {
            return Err(record);
        }
        self.records.push(record);
        self.cost = cost;
        Ok(())
    }

    /// Returns the records in chain order.
    #[must_use]
    pub fn records(&self) -> &[RecordBytes] {
        &self.records
    }

    /// Returns the records in chain order, consuming the page.
    #[must_use]
    pub fn into_records(self) -> Vec<RecordBytes> {
        self.records
    }
}

impl Serialize for RecordPage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.records.serialize(serializer)
    }
}

/// Builds a page one record at a time as the records decode, so a page
/// past its cost is refused at the first record over, before the rest of
/// the frame is turned into records.
struct PageVisitor;

impl<'de> serde::de::Visitor<'de> for PageVisitor {
    type Value = RecordPage;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "1 or more records costing at most {MAX_RECORD_PAGE} bytes"
        )
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<RecordPage, A::Error> {
        let first = seq
            .next_element::<RecordBytes>()?
            .ok_or_else(|| serde::de::Error::custom(WireError::EmptyPage))?;
        let mut page = RecordPage::new(first);
        while let Some(record) = seq.next_element::<RecordBytes>()? {
            page.push(record)
                .map_err(|_| serde::de::Error::custom(WireError::PageFull))?;
        }
        Ok(page)
    }
}

impl<'de> Deserialize<'de> for RecordPage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(PageVisitor)
    }
}

/// The answer to `Pull`: the records after the asked one, a page at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pulled {
    /// No record follows the asked one.
    UpToDate,
    /// The last records; none follow this page.
    Last(RecordPage),
    /// A page with more records after it; the sender pulls again after its last record.
    More(RecordPage),
    /// The asked record is not in the receiver's chain, so the two ledgers forked; the sender runs the ADR 0003 fork rule.
    NotInChain {
        /// The receiver's head.
        head: RecordHash,
    },
}

// Postcard structs have no field count. An absent trailing Option cannot
// be read with serde(default) alone. Decode the original v5 variants with
// exactly their old fields, and use separate tags for the extended forms.
fn plain_heartbeat<'de, D: Deserializer<'de>>(de: D) -> Result<Heartbeat, D::Error> {
    if de.is_human_readable() {
        return Heartbeat::deserialize(de);
    }
    let (attempts, running) = Deserialize::deserialize(de)?;
    Ok(Heartbeat {
        attempts,
        running,
        activity: None,
    })
}

fn plain_heartbeat_answer<'de, D: Deserializer<'de>>(de: D) -> Result<HeartbeatAnswer, D::Error> {
    if de.is_human_readable() {
        return HeartbeatAnswer::deserialize(de);
    }
    Ok(HeartbeatAnswer {
        verdicts: Deserialize::deserialize(de)?,
        decision: None,
    })
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestBody {
    /// The handshake; valid only as the first request of a session.
    Hello(Hello),
    /// Is the peer there? Answered with `Pong`.
    Ping,
    /// A per-job message, fenced by `token`.
    Job {
        /// The job and the epoch the sender believes is current.
        token: FencingToken,
        /// The message.
        body: JobRequest,
    },
    /// Asks for the chunk list of a snapshot's manifest.
    WantSnapshot {
        /// The snapshot.
        snapshot: SnapshotId,
    },
    /// Asks for the bytes of these chunks; answered with a run of `Chunk` then `ChunksDone`.
    WantChunks(ChunkBatch),
    /// Asks what the peer measured about itself; answered with `Facts`.
    Facts,
    /// Asks what the peer measured about itself as the target of a job
    /// under `harness`; answered with `Facts`. For an ACP job they also
    /// hold where the peer finds the agent and the `state_dir` its
    /// `harness.toml` gives it (`acp.agent`, `acp.state_dir`), which no
    /// fixed list can, since each job names its own agent (issue #16).
    FactsFor {
        /// The harness the job runs under.
        harness: HarnessKind,
        /// The tools whose facts the asking node reads for this job; the
        /// answer holds no fact of another tool, beside the facts that
        /// need no process and the ACP ones.
        tools: Tools,
    },
    /// Asks the peer for its advert for a job's placement (ADR 0026);
    /// answered with `Advert`. Protocol 4, unshipped.
    Advertise {
        /// The job.
        job: JobId,
        /// The harness the job's primary task runs under.
        harness: HarnessKind,
        /// The job's root on the asking node, for the layout the peer would have.
        root: AbsPath,
        /// The snapshot the job would start from or continue, for the peer's warmth.
        snapshot: Option<SnapshotId>,
        /// The secrets the job's policy names, for the peer's resolver.
        secrets: BoundedList<SecretNameText, MAX_SECRET_NAMES>,
    },
    /// One facade message for the peer's authority (ADR 0027), carried
    /// without being read; answered with `Facade`. Protocol 4, unshipped.
    Facade(FacadeMessage),
    /// A per-job message for a managed job, under the grant the sender
    /// acts under (ADR 0028). An epoch is never written for a managed job,
    /// so the grant takes the epoch's place; the receiver's authority runs
    /// the fence before it reads the body and answers `GrantRefused` with
    /// the verdict when the grant is not the job's live one.
    ManagedJob {
        /// The grant.
        token: GrantToken,
        /// The message.
        body: JobRequest,
    },
    /// The authority asks the node it granted an attempt to to run it
    /// (docs/managed-jobs.md, "Launch path"); answered with `Launch`.
    /// Protocol 4, unshipped.
    Launch(Box<LaunchRequest>),
    /// The authority asks the node that runs an attempt to spawn, cut or
    /// stop; answered with `Instruct`. Protocol 4, unshipped.
    Instruct {
        /// The grant the instruction is for.
        token: GrantToken,
        /// What to do.
        instruction: Instruction,
    },
    /// A node reports one observation of an attempt it runs to the
    /// job's authority; answered with `Report`. Protocol 4, unshipped.
    Report(Box<Report>),
    /// A node names every grant it runs to the authority; answered with
    /// `Heartbeat`. Protocol 4, unshipped.
    Heartbeat(#[serde(deserialize_with = "plain_heartbeat")] Heartbeat),
    /// Optional request for a paired spare to verify and cache one checkpoint.
    WarmCheckpoint(SnapshotId),
    /// A heartbeat with agent activity. Kept here to preserve the v5 tags.
    AgentHeartbeat(Heartbeat),
    /// Who manages the lists of jobs that changed hands, as the sender
    /// knows it; answered with `Managers` (ADR 0037). Protocol 6.
    Managers(BoundedList<Succession, MAX_MANAGERS>),
    /// Between the machine that manages a list of jobs and its backup (ADR
    /// 0037). Protocol 6.
    Backup(Box<BackupAsk>),
}

impl RequestBody {
    /// Refuses a launch path message past a list bound: a launch naming
    /// more than `MAX_TASK_LAUNCHES` tasks, a heartbeat naming more than
    /// `MAX_HEARTBEAT_ATTEMPTS` grants. Run on every request when it is
    /// parsed and before one is sent, beside the frame bound; the
    /// program, consistency and token checks are the receiver's
    /// (`LaunchRequest::check`, `Report::check`), since they answer a
    /// refusal, not a fault.
    pub fn check_bounds(&self) -> Result<(), WireError> {
        match self {
            RequestBody::Launch(request) if request.tasks.len() > MAX_TASK_LAUNCHES => {
                Err(WireError::TooMany {
                    count: request.tasks.len(),
                    max: MAX_TASK_LAUNCHES,
                })
            }
            RequestBody::Heartbeat(beat) | RequestBody::AgentHeartbeat(beat)
                if beat.attempts.len() > MAX_HEARTBEAT_ATTEMPTS =>
            {
                Err(WireError::TooMany {
                    count: beat.attempts.len(),
                    max: MAX_HEARTBEAT_ATTEMPTS,
                })
            }
            _ => Ok(()),
        }
    }
}

/// A per-job message (ADR 0003 and ADR 0005).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobRequest {
    /// Asks for the records after `after`; answered with `Records`.
    Pull {
        /// The sender's head, or the record it last saw; `None` asks from the job's first record, `Created`.
        after: Option<RecordHash>,
    },
    /// Replicates one page of records, each as its exact ledger bytes; answered with `Accepted`, `Rejected` or an epoch answer.
    Append {
        /// The records in chain order.
        records: RecordPage,
    },
    /// Asks the owner to start a move toward the sender; answered with `MoveStarted` or `Rejected`.
    MoveRequest,
    /// The owner's offer after `MoveStarted` is durable; answered with `MoveDecision`, `Rejected`, `SnapshotIncomplete` or an epoch answer.
    MoveOffer(OfferBody),
    /// Asks the target for its decision again; answered with `MoveDecision` or `MoveUndecided`.
    MoveStatus {
        /// The move.
        move_id: MoveId,
    },
    /// Asks the target to decide against the move; answered with `MoveDecision`.
    MoveAbort {
        /// The move.
        move_id: MoveId,
    },
    /// Asks the owner for the newest version of the job's harness known to
    /// have written its session (ADR 0006); answered with `KnownWriter`.
    KnownWriter,
}

/// A `MoveOffer` without its job id, which the request's fencing token carries.
///
/// The job id has one home on the wire, so a message cannot name one job in
/// its token and another in its offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferBody {
    /// The move.
    pub move_id: MoveId,
    /// The owner's head, which is the `MoveStarted` record.
    pub head: RecordHash,
    /// The snapshot the target must hold completely before it imports.
    pub snapshot: SnapshotId,
}

impl OfferBody {
    /// The full offer for `job_id`, the job the request's token names.
    #[must_use]
    pub fn for_job(self, job_id: JobId) -> MoveOffer {
        MoveOffer {
            job_id,
            move_id: self.move_id,
            head: self.head,
            snapshot: self.snapshot,
        }
    }
}

impl From<MoveOffer> for OfferBody {
    fn from(offer: MoveOffer) -> Self {
        Self {
            move_id: offer.move_id,
            head: offer.head,
            snapshot: offer.snapshot,
        }
    }
}

/// One response: the request number it answers and the body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    /// The request number.
    pub id: RequestId,
    /// The answer.
    pub body: ResponseBody,
}

/// Where a snapshot's manifest is: its byte length and the chunks that make it, in order.
///
/// The length is 1 to `MAX_MANIFEST_LEN` bytes, checked on decode before
/// any chunk is fetched, so a peer cannot make this node assemble more than
/// one manifest cap. The chunk count fits the length: each chunk holds at
/// least one byte and at most `MAX_CHUNK_LEN`. The list holds at most
/// `MAX_MANIFEST_CHUNKS` ids, so the answer fits one control frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManifestChunks {
    len: u64,
    ids: Vec<ChunkId>,
}

impl ManifestChunks {
    /// Wraps a manifest's length and chunk list if they are within bounds.
    pub fn new(len: u64, ids: Vec<ChunkId>) -> Result<Self, WireError> {
        let max = u64::try_from(MAX_MANIFEST_LEN).unwrap_or(u64::MAX);
        if len == 0 || len > max {
            return Err(WireError::ManifestSize(len));
        }
        if ids.len() > MAX_MANIFEST_CHUNKS {
            return Err(WireError::ManifestTooManyChunks(ids.len()));
        }
        let fewest = len.div_ceil(u64::try_from(MAX_CHUNK_LEN).unwrap_or(u64::MAX));
        let count = u64::try_from(ids.len()).unwrap_or(u64::MAX);
        if count < fewest || count > len {
            return Err(WireError::ManifestChunkCount {
                len,
                count: ids.len(),
            });
        }
        Ok(Self { len, ids })
    }

    /// The manifest's length in bytes.
    #[must_use]
    pub fn byte_len(&self) -> u64 {
        self.len
    }

    /// The chunks that make the manifest, in order.
    #[must_use]
    pub fn ids(&self) -> &[ChunkId] {
        &self.ids
    }
}

impl<'de> Deserialize<'de> for ManifestChunks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Unchecked {
            len: u64,
            ids: Vec<ChunkId>,
        }
        let unchecked = Unchecked::deserialize(deserializer)?;
        Self::new(unchecked.len, unchecked.ids).map_err(serde::de::Error::custom)
    }
}

// Postcard puts the same varint length and raw bytes on the wire for a
// byte slice and a sequence of u8. Its byte path copies the entire slice
// instead of visiting every element of a multi-MiB frame separately.
mod chunk_bytes {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            bytes.serialize(serializer)
        } else {
            serializer.serialize_bytes(bytes)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        if deserializer.is_human_readable() {
            Vec::deserialize(deserializer)
        } else {
            <&[u8]>::deserialize(deserializer).map(<[u8]>::to_vec)
        }
    }
}

/// What a response carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResponseBody {
    /// The acceptor's half of the handshake.
    Hello(Hello),
    /// The answer to `Ping`.
    Pong,
    /// The answer to a per-job message.
    Job(JobResponse),
    /// The manifest's byte length and ordered chunk list.
    ManifestChunks(ManifestChunks),
    /// One chunk as the store keeps it; the receiver trusts it only after it decompresses and hashes to `id`.
    Chunk {
        /// The chunk.
        id: ChunkId,
        /// One zstd frame of its bytes (ADR 0004), sent as stored.
        #[serde(with = "chunk_bytes")]
        zstd: Vec<u8>,
    },
    /// Every requested chunk was sent.
    ChunksDone,
    /// The request was understood but could not be served.
    Fault(Fault),
    /// What the node measured about itself.
    Facts(Facts),
    /// The answer to `Advertise`.
    Advert(Box<AdvertWire>),
    /// The authority's answer to a facade message, carried without being read.
    Facade(FacadeAnswer),
    /// The node's answer to `Launch`: whether it took the grant.
    Launch(LaunchAnswer),
    /// The node's answer to `Instruct`: whether it took the instruction.
    Instruct(InstructAnswer),
    /// The authority's answer to `Report`: recorded or refused.
    Report(ReportAnswer),
    /// The authority's fence verdicts on the grants a heartbeat names.
    Heartbeat(#[serde(deserialize_with = "plain_heartbeat_answer")] HeartbeatAnswer),
    /// The requested checkpoint is complete in the receiver's CAS.
    CheckpointWarm,
    /// A heartbeat answer with a request-scoped decision.
    AgentHeartbeat(HeartbeatAnswer),
    /// The receiver kept what it did not know. Protocol 6.
    Managers,
    /// The answer to `Backup`. Protocol 6.
    Backup(Box<BackupAnswer>),
}

/// The answer to a per-job message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobResponse {
    /// The records after the asked one, in chain order, or none.
    Records(Pulled),
    /// The records linked; `head` is now the receiver's head.
    Accepted {
        /// The receiver's head.
        head: RecordHash,
    },
    /// The message does not link to the receiver's head; the sender pulls after `head` or pushes the suffix.
    Rejected {
        /// The receiver's head.
        head: RecordHash,
    },
    /// The sender's epoch is older than the receiver's; the sender fetches first.
    StaleEpoch {
        /// The sender's epoch.
        yours: Epoch,
        /// The receiver's epoch.
        current: Epoch,
    },
    /// The sender's epoch is newer than the receiver's; the receiver must fetch first.
    AheadOfUs {
        /// The sender's epoch.
        yours: Epoch,
        /// The receiver's epoch.
        current: Epoch,
    },
    /// The owner started a move toward the sender.
    MoveStarted {
        /// The move.
        move_id: MoveId,
    },
    /// The target's decision, byte for byte: a `MoveImported` or `MoveAborted` record.
    MoveDecision {
        /// The record bytes.
        record: RecordBytes,
    },
    /// The target has not decided.
    MoveUndecided {
        /// The move.
        move_id: MoveId,
    },
    /// The offer links but the snapshot is not whole on the target; the sender pushes it and offers again.
    SnapshotIncomplete {
        /// The snapshot to push.
        snapshot: SnapshotId,
    },
    /// The newest version of the job's harness known to have written its
    /// session, as the owner records it; `None` from a node that does not
    /// own the job or knows none.
    KnownWriter {
        /// The version, as the harness prints it.
        version: Option<VersionText>,
    },
    /// The receiver's authority refused the grant of a `ManagedJob`
    /// request (ADR 0028). Never answered to a standalone request, as
    /// `StaleEpoch` and `AheadOfUs` are never answered to a managed one.
    GrantRefused {
        /// Why.
        verdict: FenceVerdict,
    },
}

impl JobResponse {
    /// The variant's name, for an error about an answer of the wrong kind.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            JobResponse::Records(_) => "records",
            JobResponse::Accepted { .. } => "accepted",
            JobResponse::Rejected { .. } => "rejected",
            JobResponse::StaleEpoch { .. } => "stale epoch",
            JobResponse::AheadOfUs { .. } => "ahead of us",
            JobResponse::MoveStarted { .. } => "move started",
            JobResponse::MoveDecision { .. } => "move decision",
            JobResponse::MoveUndecided { .. } => "move undecided",
            JobResponse::SnapshotIncomplete { .. } => "snapshot incomplete",
            JobResponse::KnownWriter { .. } => "known writer",
            JobResponse::GrantRefused { .. } => "grant refused",
        }
    }
}

/// The answer to a per-job message, or the receiver's verdict that the sender's epoch is not its own (ADR 0003).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fenced<T> {
    /// The receiver is at the sender's epoch and answered.
    Answer(T),
    /// The sender's epoch is older than the receiver's; the sender fetches first.
    StaleEpoch {
        /// The sender's epoch.
        yours: Epoch,
        /// The receiver's epoch.
        current: Epoch,
    },
    /// The sender's epoch is newer than the receiver's; the receiver must fetch first.
    AheadOfUs {
        /// The sender's epoch.
        yours: Epoch,
        /// The receiver's epoch.
        current: Epoch,
    },
    /// The receiver's authority refused the grant of a managed request (ADR 0028).
    GrantRefused {
        /// Why.
        verdict: FenceVerdict,
    },
}

/// The answer to `Append`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Appended {
    /// The records linked; `head` is now the receiver's head.
    Accepted {
        /// The receiver's head.
        head: RecordHash,
    },
    /// The records do not link to the receiver's head; the sender pulls after `head` or pushes the suffix.
    Rejected {
        /// The receiver's head.
        head: RecordHash,
    },
}

/// The answer to `MoveRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveRequested {
    /// The owner started a move toward the sender.
    Started {
        /// The move.
        move_id: MoveId,
    },
    /// The owner did not start a move; `head` is its head.
    Rejected {
        /// The owner's head.
        head: RecordHash,
    },
}

/// The answer to `MoveOffer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offered {
    /// The target decided: a `MoveImported` or `MoveAborted` record, byte for byte.
    Decided {
        /// The record bytes.
        record: RecordBytes,
    },
    /// The offer does not link to the target's head.
    Rejected {
        /// The target's head.
        head: RecordHash,
    },
    /// The offer links but the snapshot is not whole on the target; the sender pushes it and offers again.
    SnapshotIncomplete {
        /// The snapshot to push.
        snapshot: SnapshotId,
    },
}

/// The answer to `MoveStatus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveState {
    /// The target decided: a `MoveImported` or `MoveAborted` record, byte for byte.
    Decided {
        /// The record bytes.
        record: RecordBytes,
    },
    /// The target has not decided.
    Undecided {
        /// The move.
        move_id: MoveId,
    },
}

/// The answer to `KnownWriter`: the newest version of the job's harness
/// known to have written its session, which only the job's owner holds
/// a current record of (ADR 0006).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownWriter {
    /// The version, as the harness prints it; `None` from a node that does
    /// not own the job or knows none.
    pub version: Option<VersionText>,
}

/// One request's answer type and how it sits in the flat `JobResponse`.
pub(crate) trait JobAnswer: Sized {
    /// What the request expects, for an error about an answer of another kind.
    const KIND: &'static str;
    /// Puts the answer on the wire.
    fn into_response(self) -> JobResponse;
    /// Reads the answer off the wire, or hands back a response of another kind.
    fn from_response(response: JobResponse) -> Result<Self, JobResponse>;
}

impl JobAnswer for Pulled {
    const KIND: &'static str = "records";

    fn into_response(self) -> JobResponse {
        JobResponse::Records(self)
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::Records(pulled) => Ok(pulled),
            other => Err(other),
        }
    }
}

impl JobAnswer for Appended {
    const KIND: &'static str = "accepted or rejected";

    fn into_response(self) -> JobResponse {
        match self {
            Appended::Accepted { head } => JobResponse::Accepted { head },
            Appended::Rejected { head } => JobResponse::Rejected { head },
        }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::Accepted { head } => Ok(Appended::Accepted { head }),
            JobResponse::Rejected { head } => Ok(Appended::Rejected { head }),
            other => Err(other),
        }
    }
}

impl JobAnswer for MoveRequested {
    const KIND: &'static str = "move started or rejected";

    fn into_response(self) -> JobResponse {
        match self {
            MoveRequested::Started { move_id } => JobResponse::MoveStarted { move_id },
            MoveRequested::Rejected { head } => JobResponse::Rejected { head },
        }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::MoveStarted { move_id } => Ok(MoveRequested::Started { move_id }),
            JobResponse::Rejected { head } => Ok(MoveRequested::Rejected { head }),
            other => Err(other),
        }
    }
}

impl JobAnswer for Offered {
    const KIND: &'static str = "move decision, rejected or snapshot incomplete";

    fn into_response(self) -> JobResponse {
        match self {
            Offered::Decided { record } => JobResponse::MoveDecision { record },
            Offered::Rejected { head } => JobResponse::Rejected { head },
            Offered::SnapshotIncomplete { snapshot } => {
                JobResponse::SnapshotIncomplete { snapshot }
            }
        }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::MoveDecision { record } => Ok(Offered::Decided { record }),
            JobResponse::Rejected { head } => Ok(Offered::Rejected { head }),
            JobResponse::SnapshotIncomplete { snapshot } => {
                Ok(Offered::SnapshotIncomplete { snapshot })
            }
            other => Err(other),
        }
    }
}

impl JobAnswer for MoveState {
    const KIND: &'static str = "move decision or undecided";

    fn into_response(self) -> JobResponse {
        match self {
            MoveState::Decided { record } => JobResponse::MoveDecision { record },
            MoveState::Undecided { move_id } => JobResponse::MoveUndecided { move_id },
        }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::MoveDecision { record } => Ok(MoveState::Decided { record }),
            JobResponse::MoveUndecided { move_id } => Ok(MoveState::Undecided { move_id }),
            other => Err(other),
        }
    }
}

/// The answer to `MoveAbort`: the target's decision record.
impl JobAnswer for RecordBytes {
    const KIND: &'static str = "move decision";

    fn into_response(self) -> JobResponse {
        JobResponse::MoveDecision { record: self }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::MoveDecision { record } => Ok(record),
            other => Err(other),
        }
    }
}

impl JobAnswer for KnownWriter {
    const KIND: &'static str = "known writer";

    fn into_response(self) -> JobResponse {
        JobResponse::KnownWriter {
            version: self.version,
        }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::KnownWriter { version } => Ok(KnownWriter { version }),
            other => Err(other),
        }
    }
}

/// An epoch verdict answers any per-job request, so it reads back whatever the request.
impl<T: JobAnswer> JobAnswer for Fenced<T> {
    const KIND: &'static str = T::KIND;

    fn into_response(self) -> JobResponse {
        match self {
            Fenced::Answer(answer) => answer.into_response(),
            Fenced::StaleEpoch { yours, current } => JobResponse::StaleEpoch { yours, current },
            Fenced::AheadOfUs { yours, current } => JobResponse::AheadOfUs { yours, current },
            Fenced::GrantRefused { verdict } => JobResponse::GrantRefused { verdict },
        }
    }

    fn from_response(response: JobResponse) -> Result<Self, JobResponse> {
        match response {
            JobResponse::StaleEpoch { yours, current } => Ok(Fenced::StaleEpoch { yours, current }),
            JobResponse::AheadOfUs { yours, current } => Ok(Fenced::AheadOfUs { yours, current }),
            JobResponse::GrantRefused { verdict } => Ok(Fenced::GrantRefused { verdict }),
            other => T::from_response(other).map(Fenced::Answer),
        }
    }
}

/// Why a request could not be served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// The receiver holds no such job.
    UnknownJob,
    /// The receiver holds no such snapshot.
    UnknownSnapshot,
    /// The receiver holds no such chunk; the run of chunks stops here.
    UnknownChunk(ChunkId),
    /// The caller's budget ran out before the work finished.
    Deadline,
    /// The request is not valid at this point of the session.
    BadRequest(FaultText),
    /// The receiver failed for a reason the caller cannot act on.
    Internal(FaultText),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fault::UnknownJob => f.write_str("unknown job"),
            Fault::UnknownSnapshot => f.write_str("unknown snapshot"),
            Fault::UnknownChunk(id) => write!(f, "unknown chunk {id}"),
            Fault::Deadline => f.write_str("the budget ran out"),
            Fault::BadRequest(text) => write!(f, "bad request: {text}"),
            Fault::Internal(text) => write!(f, "peer failure: {text}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;

    fn bytes32<T: Copy + fmt::Debug>(wrap: fn([u8; 32]) -> T) -> impl Strategy<Value = T> {
        any::<[u8; 32]>().prop_map(wrap)
    }

    fn bytes16<T: Copy + fmt::Debug>(wrap: fn([u8; 16]) -> T) -> impl Strategy<Value = T> {
        any::<[u8; 16]>().prop_map(wrap)
    }

    fn epoch() -> impl Strategy<Value = Epoch> {
        (1..=u64::MAX).prop_filter_map("epoch zero does not exist", Epoch::new)
    }

    fn text<const MAX: usize>() -> impl Strategy<Value = BoundedText<MAX>> {
        "[ -~]{0,256}".prop_map(|s| BoundedText::truncated(&s))
    }

    fn hello() -> impl Strategy<Value = Hello> {
        (
            bytes32(NodeId::from_bytes),
            any::<u16>(),
            text::<MAX_VERSION_LEN>(),
            any::<u64>(),
        )
            .prop_map(|(node, protocol_version, fabric_version, clock_ms)| Hello {
                node,
                protocol_version,
                fabric_version,
                clock_ms,
            })
    }

    fn record() -> impl Strategy<Value = RecordBytes> {
        vec(any::<u8>(), 1..64).prop_map(|bytes| RecordBytes::new(bytes).unwrap())
    }

    fn records() -> impl Strategy<Value = RecordPage> {
        vec(record(), 1..4).prop_map(page_of)
    }

    fn job_request() -> impl Strategy<Value = JobRequest> {
        prop_oneof![
            proptest::option::of(bytes32(RecordHash::from_bytes))
                .prop_map(|after| JobRequest::Pull { after }),
            records().prop_map(|records| JobRequest::Append { records }),
            Just(JobRequest::MoveRequest),
            (
                bytes16(MoveId::from_bytes),
                bytes32(RecordHash::from_bytes),
                bytes32(SnapshotId::from_bytes),
            )
                .prop_map(|(move_id, head, snapshot)| JobRequest::MoveOffer(
                    OfferBody {
                        move_id,
                        head,
                        snapshot,
                    }
                )),
            bytes16(MoveId::from_bytes).prop_map(|move_id| JobRequest::MoveStatus { move_id }),
            bytes16(MoveId::from_bytes).prop_map(|move_id| JobRequest::MoveAbort { move_id }),
            Just(JobRequest::KnownWriter),
        ]
    }

    fn request_body() -> impl Strategy<Value = RequestBody> {
        prop_oneof![
            hello().prop_map(RequestBody::Hello),
            Just(RequestBody::Ping),
            (bytes16(JobId::from_bytes), epoch(), job_request()).prop_map(
                |(job_id, epoch, body)| {
                    RequestBody::Job {
                        token: FencingToken { job_id, epoch },
                        body,
                    }
                }
            ),
            bytes32(SnapshotId::from_bytes)
                .prop_map(|snapshot| RequestBody::WantSnapshot { snapshot }),
            proptest::collection::btree_set(bytes32(ChunkId::from_bytes), 1..=MAX_CHUNK_BATCH)
                .prop_filter_map("batch", |ids| ChunkBatch::new(ids.into_iter().collect())
                    .ok())
                .prop_map(RequestBody::WantChunks),
            Just(RequestBody::Facts),
            (
                harness(),
                proptest::collection::btree_set("[a-z][a-z.]{0,15}", 0..=MAX_TOOLS)
            )
                .prop_map(|(harness, names)| RequestBody::FactsFor {
                    harness,
                    tools: Tools::new(names.iter().map(|name| ToolName::truncated(name)).collect())
                        .expect("a set is sorted and holds no name twice"),
                }),
            (
                bytes16(JobId::from_bytes),
                harness(),
                proptest::option::of(bytes32(SnapshotId::from_bytes)),
                vec("[A-Z0-9_]{1,16}", 0..=MAX_SECRET_NAMES)
            )
                .prop_map(|(job, harness, snapshot, secrets)| RequestBody::Advertise {
                    job,
                    harness,
                    root: AbsPath::parse("/Users/me/fabric/job").unwrap(),
                    snapshot,
                    secrets: BoundedList::new(
                        secrets
                            .iter()
                            .map(|s| SecretNameText::truncated(s))
                            .collect()
                    )
                    .unwrap(),
                }),
            vec(any::<u8>(), 0..256)
                .prop_map(|bytes| RequestBody::Facade(FacadeMessage::new(bytes).unwrap())),
            launch_request().prop_map(|request| RequestBody::Launch(Box::new(request))),
            (grant(), instruction())
                .prop_map(|(token, instruction)| RequestBody::Instruct { token, instruction }),
            report().prop_map(|report| RequestBody::Report(Box::new(report))),
            (vec(grant(), 0..=MAX_HEARTBEAT_ATTEMPTS), any::<bool>()).prop_map(
                |(attempts, running)| {
                    RequestBody::Heartbeat(Heartbeat {
                        attempts,
                        running,
                        activity: None,
                    })
                }
            ),
        ]
    }

    fn generation() -> impl Strategy<Value = fabric_core::managed::Generation> {
        (1..=u64::MAX).prop_filter_map("generation zero does not exist", |n| {
            fabric_core::managed::Generation::new(n)
        })
    }

    fn grant() -> impl Strategy<Value = GrantToken> {
        (
            bytes16(JobId::from_bytes),
            bytes16(fabric_core::managed::AttemptId::from_bytes),
            generation(),
        )
            .prop_map(|(job, attempt, generation)| GrantToken {
                job,
                attempt,
                generation,
            })
    }

    fn task_launch() -> impl Strategy<Value = fabric_core::managed::launch::TaskLaunch> {
        use fabric_core::managed::{Program, TaskClass};
        (
            bytes16(fabric_core::managed::TaskId::from_bytes),
            prop_oneof![Just(TaskClass::Build), Just(TaskClass::Test)],
            vec("[a-z][ -~]{0,15}", 1..4),
        )
            .prop_map(
                |(task, class, argv)| fabric_core::managed::launch::TaskLaunch {
                    task,
                    class,
                    program: Program {
                        argv,
                        cwd: None,
                        env_allowlist: Vec::new(),
                    },
                },
            )
    }

    fn launch_request() -> impl Strategy<Value = LaunchRequest> {
        use fabric_core::managed::{Intent, JobPolicy, RestartPolicy, SourceBinding};
        (
            grant(),
            bytes16(fabric_core::managed::TaskId::from_bytes),
            harness(),
            "[ -~]{0,64}",
            proptest::option::of((bytes32(SnapshotId::from_bytes), bytes32(NodeId::from_bytes))),
            vec(task_launch(), 0..4),
        )
            .prop_map(
                |(token, task, harness, goal, checkpoint, tasks)| LaunchRequest {
                    token,
                    task,
                    intent: Intent {
                        goal,
                        harness,
                        acceptance: Vec::new(),
                    },
                    source: SourceBinding::Empty,
                    policy: JobPolicy::m2_defaults(RestartPolicy::Block),
                    initial_checkpoint: checkpoint.map(|(s, _)| s),
                    snapshot_at: checkpoint.map(|(_, n)| n),
                    tasks,
                    continuation: None,
                    package: None,
                    managed_by: succession(),
                    ran_before: true,
                },
            )
    }

    /// A list that changed hands once, with a signature nothing checks here.
    fn succession() -> Succession {
        use fabric_core::managed::Term;
        use fabric_core::managed::succession::{Appointment, Signature};
        let (from, to) = (NodeId::from_bytes([1; 32]), NodeId::from_bytes([2; 32]));
        Succession::founded(from, [3; 16]).then(Appointment {
            term: Term::FIRST.next().unwrap(),
            from,
            to,
            signature: Signature::from_bytes([4; 64]),
        })
    }

    fn instruction() -> impl Strategy<Value = Instruction> {
        use fabric_core::managed::launch::AfterCut;
        prop_oneof![
            task_launch().prop_map(Instruction::Spawn),
            Just(Instruction::Checkpoint {
                then: AfterCut::Resume
            }),
            Just(Instruction::Checkpoint {
                then: AfterCut::End
            }),
            "[ -~]{0,64}".prop_map(|reason| Instruction::Stop { reason }),
        ]
    }

    fn report() -> impl Strategy<Value = Report> {
        use fabric_core::managed::{ExitOutcome, Observation};
        (grant(), proptest::option::of(any::<i32>()), any::<bool>()).prop_map(
            |(token, code, started)| Report {
                token,
                observation: if started {
                    Observation::Started {
                        attempt: token.attempt,
                        generation: token.generation,
                    }
                } else {
                    Observation::Exited {
                        attempt: token.attempt,
                        generation: token.generation,
                        outcome: ExitOutcome::Failed { code },
                    }
                },
            },
        )
    }

    fn launch_path_answer() -> impl Strategy<Value = ResponseBody> {
        use fabric_core::managed::launch::{InstructRefusal, LaunchRefusal, ReportRefusal};
        prop_oneof![
            Just(ResponseBody::Launch(LaunchAnswer::Accepted)),
            Just(ResponseBody::Launch(LaunchAnswer::Refused {
                reason: LaunchRefusal::AlreadyLaunched
            })),
            generation().prop_map(|current| ResponseBody::Launch(LaunchAnswer::Refused {
                reason: LaunchRefusal::Superseded { current }
            })),
            Just(ResponseBody::Instruct(InstructAnswer::Accepted)),
            "[ -~]{0,32}".prop_map(|what| ResponseBody::Instruct(InstructAnswer::Refused {
                reason: InstructRefusal::Busy { what }
            })),
            (1..=u64::MAX)
                .prop_filter_map("revision zero does not exist", |n| {
                    fabric_core::managed::WorkRevision::new(n)
                })
                .prop_map(|revision| ResponseBody::Report(ReportAnswer::Recorded { revision })),
            generation().prop_map(|current| ResponseBody::Report(ReportAnswer::Refused {
                reason: ReportRefusal::StaleGeneration { current }
            })),
            proptest::option::of(generation()).prop_map(|by| ResponseBody::Report(
                ReportAnswer::Refused {
                    reason: ReportRefusal::Superseded { by }
                }
            )),
            vec(
                (
                    bytes16(fabric_core::managed::AttemptId::from_bytes),
                    prop_oneof![
                        Just(FenceVerdict::Live),
                        Just(FenceVerdict::UnknownJob),
                        Just(FenceVerdict::UnknownAttempt),
                        generation().prop_map(|current| FenceVerdict::Stale { current }),
                        proptest::option::of(generation())
                            .prop_map(|by| FenceVerdict::Superseded { by }),
                        Just(FenceVerdict::NotWritable {
                            status: fabric_core::managed::AttemptStatus::Unknown
                        }),
                        (bytes32(NodeId::from_bytes), bytes32(NodeId::from_bytes))
                            .prop_map(|(granted, from)| FenceVerdict::WrongNode { granted, from }),
                    ]
                ),
                0..=MAX_HEARTBEAT_ATTEMPTS
            )
            .prop_map(|verdicts| ResponseBody::Heartbeat(HeartbeatAnswer {
                verdicts,
                decision: None
            })),
        ]
    }

    fn advert() -> impl Strategy<Value = AdvertWire> {
        (
            bytes32(NodeId::from_bytes),
            vec(
                (harness(), "[0-9]{1,3}\\.[0-9]{1,3}\\.[0-9]{1,3}"),
                0..=MAX_ADVERT_HARNESSES,
            ),
            any::<u32>(),
            any::<u64>(),
            any::<bool>(),
            any::<bool>(),
            any::<u64>(),
            vec("[A-Z0-9_]{1,16}", 0..=MAX_SECRET_NAMES),
        )
            .prop_map(
                |(node, harnesses, load, free, chain, workspace, at, secrets)| AdvertWire {
                    node,
                    os: PlatformText::truncated("macos"),
                    arch: PlatformText::truncated("arm64"),
                    harnesses: BoundedList::new(
                        harnesses
                            .into_iter()
                            .map(|(kind, version)| (kind, VersionText::truncated(&version)))
                            .collect(),
                    )
                    .unwrap(),
                    home: AbsPath::parse("/Users/me").unwrap(),
                    root: AbsPath::parse("/Users/me/fabric/job").unwrap(),
                    load_1m_milli: load,
                    free_disk_bytes: free,
                    bundle_chain: chain,
                    workspace,
                    measured_at_ms: at,
                    secrets_unresolved: BoundedList::new(
                        secrets
                            .iter()
                            .map(|s| SecretNameText::truncated(s))
                            .collect(),
                    )
                    .unwrap(),
                },
            )
    }

    fn harness() -> impl Strategy<Value = HarnessKind> {
        prop_oneof![
            Just(HarnessKind::ClaudeCode),
            Just(HarnessKind::Codex),
            Just(HarnessKind::OpenCode),
            Just(HarnessKind::Pi),
            Just(HarnessKind::GeminiCli),
            Just(HarnessKind::CursorAgent),
            ("[a-z][a-z0-9._-]{0,15}", vec("[ -~]{0,16}", 0..3)).prop_map(|(program, args)| {
                HarnessKind::Acp {
                    program: fabric_core::harness::ProgramName::parse(&program)
                        .expect("the pattern makes a valid program name"),
                    args,
                }
            }),
        ]
    }

    fn facts() -> impl Strategy<Value = Facts> {
        proptest::collection::btree_map("[a-z.]{1,64}", "[ -~]{0,128}", 0..8).prop_map(|map| {
            Facts::new(
                map.into_iter()
                    .map(|(name, value)| {
                        (
                            BoundedText::truncated(&name),
                            BoundedText::truncated(&value),
                        )
                    })
                    .collect(),
            )
            .unwrap()
        })
    }

    fn job_response() -> impl Strategy<Value = JobResponse> {
        prop_oneof![
            Just(JobResponse::Records(Pulled::UpToDate)),
            records().prop_map(|page| JobResponse::Records(Pulled::Last(page))),
            records().prop_map(|page| JobResponse::Records(Pulled::More(page))),
            bytes32(RecordHash::from_bytes)
                .prop_map(|head| JobResponse::Records(Pulled::NotInChain { head })),
            bytes32(RecordHash::from_bytes).prop_map(|head| JobResponse::Accepted { head }),
            bytes32(RecordHash::from_bytes).prop_map(|head| JobResponse::Rejected { head }),
            (epoch(), epoch())
                .prop_map(|(yours, current)| JobResponse::StaleEpoch { yours, current }),
            (epoch(), epoch())
                .prop_map(|(yours, current)| JobResponse::AheadOfUs { yours, current }),
            bytes16(MoveId::from_bytes).prop_map(|move_id| JobResponse::MoveStarted { move_id }),
            record().prop_map(|record| JobResponse::MoveDecision { record }),
            bytes16(MoveId::from_bytes).prop_map(|move_id| JobResponse::MoveUndecided { move_id }),
            bytes32(SnapshotId::from_bytes)
                .prop_map(|snapshot| JobResponse::SnapshotIncomplete { snapshot }),
            proptest::option::of(text::<MAX_VERSION_LEN>())
                .prop_map(|version| JobResponse::KnownWriter { version }),
        ]
    }

    fn fault() -> impl Strategy<Value = Fault> {
        prop_oneof![
            Just(Fault::UnknownJob),
            Just(Fault::UnknownSnapshot),
            bytes32(ChunkId::from_bytes).prop_map(Fault::UnknownChunk),
            Just(Fault::Deadline),
            text::<MAX_FAULT_TEXT>().prop_map(Fault::BadRequest),
            text::<MAX_FAULT_TEXT>().prop_map(Fault::Internal),
        ]
    }

    fn response_body() -> impl Strategy<Value = ResponseBody> {
        prop_oneof![
            hello().prop_map(ResponseBody::Hello),
            Just(ResponseBody::Pong),
            job_response().prop_map(ResponseBody::Job),
            vec(bytes32(ChunkId::from_bytes), 1..8)
                .prop_flat_map(|ids| {
                    let count = u64::try_from(ids.len()).unwrap();
                    (count..=count * 1024, Just(ids))
                })
                .prop_map(|(len, ids)| ResponseBody::ManifestChunks(
                    ManifestChunks::new(len, ids).unwrap()
                )),
            (bytes32(ChunkId::from_bytes), vec(any::<u8>(), 0..64))
                .prop_map(|(id, zstd)| ResponseBody::Chunk { id, zstd }),
            Just(ResponseBody::ChunksDone),
            fault().prop_map(ResponseBody::Fault),
            facts().prop_map(ResponseBody::Facts),
            advert().prop_map(|advert| ResponseBody::Advert(Box::new(advert))),
            vec(any::<u8>(), 0..256)
                .prop_map(|bytes| ResponseBody::Facade(FacadeAnswer::new(bytes).unwrap())),
            launch_path_answer(),
        ]
    }

    /// A facade message or answer past its bound is refused when parsed and
    /// when decoded, so the link never buffers more than the protocol allows.
    #[test]
    fn facade_bytes_past_their_bound_are_refused() {
        assert!(FacadeMessage::new(vec![0; MAX_FACADE_MESSAGE]).is_ok());
        assert!(FacadeMessage::new(vec![0; MAX_FACADE_MESSAGE + 1]).is_err());
        let over = encode(&vec![0u8; MAX_FACADE_MESSAGE + 1]).unwrap();
        assert!(decode::<FacadeMessage>(&over).is_err());
        let over = encode(&vec![0u8; MAX_SECRET_NAMES + 1]).unwrap();
        assert!(decode::<BoundedList<u8, MAX_SECRET_NAMES>>(&over).is_err());
        let fits = encode(&vec![0u8; MAX_SECRET_NAMES]).unwrap();
        assert!(decode::<BoundedList<u8, MAX_SECRET_NAMES>>(&fits).is_ok());
    }

    proptest! {
        #[test]
        fn requests_round_trip(id in any::<u64>(), budget_ms in any::<u32>(), body in request_body()) {
            let request = Request { id: RequestId(id), budget_ms, body };
            let bytes = encode(&request).unwrap();
            prop_assert_eq!(decode::<Request>(&bytes).unwrap(), request);
        }

        #[test]
        fn responses_round_trip(id in any::<u64>(), body in response_body()) {
            let response = Response { id: RequestId(id), body };
            let bytes = encode(&response).unwrap();
            prop_assert_eq!(decode::<Response>(&bytes).unwrap(), response);
        }

        #[test]
        fn random_bytes_never_panic(bytes in vec(any::<u8>(), 0..512)) {
            let _ = decode::<Request>(&bytes);
            let _ = decode::<Response>(&bytes);
        }
    }

    #[test]
    fn bulk_chunk_bytes_preserve_the_protocol_and_reject_short_frames() {
        let id = ChunkId::of(b"content");
        for len in [0, 1, 127, 128, 16_383, 16_384, 1 << 20] {
            let zstd = vec![0xa5; len];
            // Variant 4, followed by its fields as serialized by the old Vec<u8> path.
            let mut original = encode(&(4_u32, id, &zstd)).unwrap();
            let body = ResponseBody::Chunk { id, zstd };
            assert_eq!(encode(&body).unwrap(), original);
            assert_eq!(decode::<ResponseBody>(&original).unwrap(), body);
            original.pop();
            assert!(decode::<ResponseBody>(&original).is_err());
        }
    }

    #[test]
    fn a_chunk_batch_naming_an_id_twice_does_not_decode() {
        let (x, y) = (ChunkId::of(b"x"), ChunkId::of(b"y"));
        assert!(matches!(
            ChunkBatch::new(vec![x, y, x]),
            Err(WireError::DuplicateChunk(id)) if id == x
        ));
        assert!(decode::<ChunkBatch>(&encode(&vec![x, x]).unwrap()).is_err());
    }

    #[test]
    fn a_chunk_batch_beyond_the_cap_does_not_decode() {
        let ids: Vec<ChunkId> = (0..=MAX_CHUNK_BATCH)
            .map(|n| ChunkId::of(&n.to_le_bytes()))
            .collect();
        assert!(matches!(
            ChunkBatch::new(ids.clone()),
            Err(WireError::BatchSize(257))
        ));
        let bytes = encode(&ids).unwrap();
        assert!(decode::<ChunkBatch>(&bytes).is_err());
        assert!(matches!(
            ChunkBatch::new(Vec::new()),
            Err(WireError::BatchSize(0))
        ));
    }

    #[test]
    fn bounded_text_is_capped_on_decode_and_truncated_on_a_boundary() {
        let long = "e".repeat(MAX_FAULT_TEXT + 1);
        assert!(FaultText::new(long.clone()).is_err());
        assert!(decode::<FaultText>(&encode(&long).unwrap()).is_err());
        let multibyte = "\u{20ac}".repeat(MAX_FAULT_TEXT);
        let cut = FaultText::truncated(&multibyte);
        assert_eq!(cut.as_str().len(), MAX_FAULT_TEXT - 1);
        assert_eq!(cut.as_str().chars().count(), (MAX_FAULT_TEXT - 1) / 3);
    }

    fn page_of(records: Vec<RecordBytes>) -> RecordPage {
        let mut records = records.into_iter();
        let mut page = RecordPage::new(records.next().unwrap());
        for record in records {
            page.push(record).unwrap();
        }
        page
    }

    /// The largest page, as one record of the ledger's largest size or as
    /// many small records, fits the control frame in an `Append` request and
    /// in a `Records` answer.
    #[test]
    fn a_full_page_of_records_fits_the_control_frame() {
        use crate::frame::MAX_CONTROL_FRAME;

        let largest = RecordBytes::new(vec![7; MAX_RECORD_LEN]).unwrap();
        assert_eq!(
            encode(&largest).unwrap().len(),
            largest.cost(),
            "the length prefix of the largest record is RECORD_PREFIX bytes"
        );
        let small = (0..MAX_RECORD_PAGE / (1 + RECORD_PREFIX))
            .map(|_| RecordBytes::new(vec![7]).unwrap())
            .collect();
        for page in [page_of(vec![largest]), page_of(small)] {
            let token = FencingToken {
                job_id: JobId::from_bytes([u8::MAX; 16]),
                epoch: Epoch::new(u64::MAX).unwrap(),
            };
            let append = Request {
                id: RequestId(u64::MAX),
                budget_ms: u32::MAX,
                body: RequestBody::Job {
                    token,
                    body: JobRequest::Append {
                        records: page.clone(),
                    },
                },
            };
            let answer = Response {
                id: RequestId(u64::MAX),
                body: ResponseBody::Job(JobResponse::Records(Pulled::More(page))),
            };
            for bytes in [encode(&append).unwrap(), encode(&answer).unwrap()] {
                // The frame counts its version byte too.
                assert!(bytes.len() < MAX_CONTROL_FRAME, "{} bytes", bytes.len());
            }
        }
    }

    /// A record above the ledger's bound, or a page above its budget, does
    /// not decode, and a full page refuses one more record.
    #[test]
    fn records_and_pages_are_bounded_on_decode() {
        assert!(matches!(
            RecordBytes::new(vec![0; MAX_RECORD_LEN + 1]),
            Err(WireError::RecordSize(_))
        ));
        assert!(decode::<RecordBytes>(&encode(&vec![0u8; MAX_RECORD_LEN + 1]).unwrap()).is_err());
        assert!(decode::<RecordBytes>(&encode(&Vec::<u8>::new()).unwrap()).is_err());

        let mut page = page_of(vec![RecordBytes::new(vec![1; MAX_RECORD_LEN]).unwrap()]);
        let one_more = RecordBytes::new(vec![2]).unwrap();
        assert_eq!(page.push(one_more.clone()), Err(one_more));
        let over: Vec<Vec<u8>> = vec![vec![1; MAX_RECORD_LEN], vec![2]];
        assert!(decode::<RecordPage>(&encode(&over).unwrap()).is_err());
    }

    /// An empty page does not decode, so an `Append` of nothing or a
    /// `More` page with no last record to pull after cannot arrive.
    #[test]
    fn an_empty_page_does_not_decode() {
        assert!(decode::<RecordPage>(&encode(&Vec::<Vec<u8>>::new()).unwrap()).is_err());
    }

    /// A manifest above the cap a reader decodes, or a chunk list that
    /// cannot make the stated length, is refused before any chunk is fetched.
    #[test]
    fn a_manifest_outside_its_bounds_does_not_decode() {
        let max = u64::try_from(MAX_MANIFEST_LEN).unwrap();
        let per_chunk = u64::try_from(MAX_CHUNK_LEN).unwrap();
        let ids =
            |n: u64| -> Vec<ChunkId> { (0..n).map(|i| ChunkId::of(&i.to_le_bytes())).collect() };
        let whole = max / per_chunk;
        assert!(ManifestChunks::new(max, ids(whole)).is_ok());
        let refused = [
            (max + 1, ids(whole + 1), "longer than the cap"),
            (0, ids(1), "empty"),
            (per_chunk + 1, ids(1), "a chunk above the chunk cap"),
            (2, ids(3), "a chunk of no bytes"),
        ];
        for (len, ids, why) in refused {
            #[derive(Serialize)]
            struct Unchecked {
                len: u64,
                ids: Vec<ChunkId>,
            }
            let bytes = encode(&Unchecked { len, ids }).unwrap();
            assert!(decode::<ManifestChunks>(&bytes).is_err(), "{why}");
        }
    }

    /// A fact list out of order, with a repeated name or over the cap does
    /// not decode, so a name has one value and the list one byte form.
    #[test]
    fn a_fact_list_is_sorted_unique_and_bounded_on_decode() {
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let refused = [
            vec![pair("node.version", "v22"), pair("home", "/Users/x")],
            vec![pair("home", "/Users/x"), pair("home", "/Users/y")],
            (0..=MAX_FACTS)
                .map(|i| pair(&format!("f{i:03}"), "v"))
                .collect(),
        ];
        for facts in refused {
            assert!(
                decode::<Facts>(&encode(&facts).unwrap()).is_err(),
                "{facts:?}"
            );
        }
        let ok = vec![pair("home", "/Users/x"), pair("node.version", "v22")];
        let facts = decode::<Facts>(&encode(&ok).unwrap()).unwrap();
        assert_eq!(facts.get("node.version"), Some("v22"));
        assert_eq!(facts.get("pnpm.version"), None);
    }

    /// A tool list is strictly sorted and holds at most `MAX_TOOLS`
    /// names, on decode as on make, so a peer cannot ask for one tool
    /// twice or for an unbounded list.
    #[test]
    fn a_tool_list_is_sorted_unique_and_bounded() {
        let names = |list: &[&str]| list.iter().map(|name| ToolName::truncated(name)).collect();
        let tools = Tools::new(names(&["git", "node", "user"])).unwrap();
        assert_eq!(tools.iter().collect::<Vec<_>>(), ["git", "node", "user"]);
        assert!(matches!(
            Tools::new(names(&["node", "git"])),
            Err(WireError::ToolOrder(name)) if name == "git"
        ));
        assert!(matches!(
            Tools::new(names(&["git", "git"])),
            Err(WireError::ToolOrder(_))
        ));
        let many: Vec<String> = (0..=MAX_TOOLS).map(|n| format!("t{n:03}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(matches!(
            Tools::new(names(&many)),
            Err(WireError::ToolCount(n)) if n == MAX_TOOLS + 1
        ));
        let unsorted = encode(&vec![
            ToolName::truncated("node"),
            ToolName::truncated("git"),
        ])
        .unwrap();
        assert!(decode::<Tools>(&unsorted).is_err());
        let sorted = encode(&tools).unwrap();
        assert_eq!(decode::<Tools>(&sorted).unwrap(), tools);
    }

    /// A list clamped to an answer is one `Facts::new` accepts: sorted, one
    /// value per name, the first given, and at most `MAX_FACTS` names, the
    /// first in order.
    #[test]
    fn a_clamped_fact_list_is_sorted_unique_and_bounded() {
        let pair =
            |name: &str, value: &str| (FactName::truncated(name), FactValue::truncated(value));
        let facts = Facts::clamped(vec![
            pair("node.version", "v22"),
            pair("home", "/Users/x"),
            pair("home", "/Users/y"),
        ]);
        assert_eq!(
            facts.iter().collect::<Vec<_>>(),
            [("home", "/Users/x"), ("node.version", "v22")]
        );
        let many: Vec<_> = (0..=MAX_FACTS)
            .rev()
            .map(|i| pair(&format!("f{i:03}"), "v"))
            .collect();
        let facts = Facts::clamped(many);
        assert_eq!(facts.iter().count(), MAX_FACTS);
        assert_eq!(facts.get("f000"), Some("v"));
        assert_eq!(facts.get(&format!("f{MAX_FACTS:03}")), None);
        assert_eq!(decode::<Facts>(&encode(&facts).unwrap()).unwrap(), facts);
    }

    /// The longest chunk list a manifest may have fits the control frame in
    /// its answer, so the server never fails to write it; one id more is
    /// refused when the answer is built.
    #[test]
    fn the_longest_manifest_chunk_list_fits_the_control_frame() {
        use crate::frame::MAX_CONTROL_FRAME;

        assert_eq!(encode(&ChunkId::of(b"x")).unwrap().len(), CHUNK_ID_LEN);
        let ids: Vec<ChunkId> = (0..=MAX_MANIFEST_CHUNKS)
            .map(|n| ChunkId::of(&n.to_le_bytes()))
            .collect();
        let len = u64::try_from(MAX_MANIFEST_LEN).unwrap();
        assert!(matches!(
            ManifestChunks::new(len, ids.clone()),
            Err(WireError::ManifestTooManyChunks(n)) if n == MAX_MANIFEST_CHUNKS + 1
        ));
        let longest = ManifestChunks::new(len, ids[..MAX_MANIFEST_CHUNKS].to_vec()).unwrap();
        let answer = Response {
            id: RequestId(u64::MAX),
            body: ResponseBody::ManifestChunks(longest),
        };
        // The frame counts its version byte too.
        assert!(encode(&answer).unwrap().len() < MAX_CONTROL_FRAME);
    }

    /// Every answer kind a request takes reads back as itself, an epoch
    /// verdict reads back for any request, and every other kind is refused.
    #[test]
    fn a_job_answer_of_a_kind_the_request_does_not_take_is_refused() {
        /// Whether a request whose answer is `T` takes the response.
        type Accepts = fn(&JobResponse) -> bool;
        fn accepts<T: JobAnswer>(response: &JobResponse) -> bool {
            Fenced::<T>::from_response(response.clone()).is_ok()
        }
        let head = RecordHash::from_bytes([1; 32]);
        let record = RecordBytes::new(vec![1]).unwrap();
        let move_id = MoveId::from_bytes([2; 16]);
        let epoch = Epoch::new(1).unwrap();
        let page = page_of(vec![record.clone()]);
        let all = [
            JobResponse::Records(Pulled::More(page)),
            JobResponse::Records(Pulled::NotInChain { head }),
            JobResponse::Accepted { head },
            JobResponse::Rejected { head },
            JobResponse::MoveStarted { move_id },
            JobResponse::MoveDecision { record },
            JobResponse::MoveUndecided { move_id },
            JobResponse::SnapshotIncomplete {
                snapshot: SnapshotId::from_bytes([3; 32]),
            },
            JobResponse::StaleEpoch {
                yours: epoch,
                current: epoch,
            },
            JobResponse::AheadOfUs {
                yours: epoch,
                current: epoch,
            },
            JobResponse::GrantRefused {
                verdict: FenceVerdict::Superseded { by: None },
            },
        ];
        let takes: [(&str, Accepts, &[&str]); 6] = [
            ("pull", accepts::<Pulled>, &["records"]),
            ("append", accepts::<Appended>, &["accepted", "rejected"]),
            (
                "move request",
                accepts::<MoveRequested>,
                &["move started", "rejected"],
            ),
            (
                "offer",
                accepts::<Offered>,
                &["move decision", "rejected", "snapshot incomplete"],
            ),
            (
                "move status",
                accepts::<MoveState>,
                &["move decision", "move undecided"],
            ),
            ("move abort", accepts::<RecordBytes>, &["move decision"]),
        ];
        for (request, accepts, kinds) in takes {
            for response in &all {
                let fenced = matches!(
                    response,
                    JobResponse::StaleEpoch { .. }
                        | JobResponse::AheadOfUs { .. }
                        | JobResponse::GrantRefused { .. }
                );
                assert_eq!(
                    accepts(response),
                    fenced || kinds.contains(&response.kind()),
                    "{request} and {}",
                    response.kind()
                );
            }
        }
    }

    /// A managed request presents the grant where a standalone one
    /// presents the epoch, and the two verdicts never cross (ADR 0028).
    #[test]
    fn a_managed_request_carries_a_grant_and_never_an_epoch() {
        use fabric_core::managed::Generation;
        let token = GrantToken {
            job: JobId::from_bytes([1; 16]),
            attempt: fabric_core::managed::AttemptId::from_bytes([2; 16]),
            generation: Generation::new(3).unwrap(),
        };
        let record = RecordPage::new(RecordBytes::new(vec![7u8; 8]).unwrap());
        let managed = RequestBody::ManagedJob {
            token,
            body: JobRequest::Append {
                records: record.clone(),
            },
        };
        let bytes = encode(&managed).unwrap();
        assert_eq!(decode::<RequestBody>(&bytes).unwrap(), managed);
        // The bytes hold the grant's generation and no epoch: the standalone
        // form of the same append differs in its token alone.
        let standalone = RequestBody::Job {
            token: FencingToken {
                job_id: token.job,
                epoch: Epoch::new(3).unwrap(),
            },
            body: JobRequest::Append { records: record },
        };
        assert_ne!(encode(&standalone).unwrap(), bytes);
        // The grant verdict reads back inside Fenced for any answer kind,
        // and names itself.
        let refused = JobResponse::GrantRefused {
            verdict: FenceVerdict::Stale {
                current: Generation::new(4).unwrap(),
            },
        };
        assert_eq!(refused.kind(), "grant refused");
        let fenced: Fenced<Appended> = Fenced::from_response(refused.clone()).unwrap();
        assert!(matches!(fenced, Fenced::GrantRefused { .. }));
        assert_eq!(fenced.into_response(), refused);
        // A plain heartbeat carries grants alone and gets fence verdicts.
        let beat = RequestBody::Heartbeat(Heartbeat {
            activity: None,
            attempts: vec![token; 2],
            running: true,
        });
        let bytes = encode(&beat).unwrap();
        assert_eq!(decode::<RequestBody>(&bytes).unwrap(), beat);
        let over = RequestBody::Heartbeat(Heartbeat {
            activity: None,
            attempts: vec![token; MAX_HEARTBEAT_ATTEMPTS + 1],
            running: true,
        });
        assert!(matches!(
            over.check_bounds(),
            Err(WireError::TooMany { count, max }) if count == MAX_HEARTBEAT_ATTEMPTS + 1 && max == MAX_HEARTBEAT_ATTEMPTS
        ));
        let answer = ResponseBody::Heartbeat(HeartbeatAnswer {
            decision: None,
            verdicts: vec![
                (token.attempt, FenceVerdict::Live),
                (token.attempt, FenceVerdict::Superseded { by: None }),
            ],
        });
        let bytes = encode(&answer).unwrap();
        assert_eq!(decode::<ResponseBody>(&bytes).unwrap(), answer);
    }

    #[test]
    fn plain_heartbeats_keep_the_original_v5_bytes_and_json() {
        let beat = Heartbeat {
            attempts: vec![],
            running: true,
            activity: None,
        };
        let answer = HeartbeatAnswer {
            verdicts: vec![],
            decision: None,
        };
        let old_beat = serde_json::json!({"attempts": [], "running": true});
        let old_answer = serde_json::json!({"verdicts": []});
        assert_eq!(
            serde_json::from_value::<Heartbeat>(old_beat.clone()).unwrap(),
            beat
        );
        assert_eq!(
            serde_json::from_value::<HeartbeatAnswer>(old_answer.clone()).unwrap(),
            answer
        );
        assert_eq!(serde_json::to_value(&beat).unwrap(), old_beat);
        assert_eq!(serde_json::to_value(&answer).unwrap(), old_answer);

        // Tag 13, an empty vector, then (only on the request) running=true.
        let request = RequestBody::Heartbeat(beat);
        let response = ResponseBody::Heartbeat(answer);
        assert_eq!(encode(&request).unwrap(), [13, 0, 1]);
        assert_eq!(decode::<RequestBody>(&[13, 0, 1]).unwrap(), request);
        assert_eq!(encode(&response).unwrap(), [13, 0]);
        assert_eq!(decode::<ResponseBody>(&[13, 0]).unwrap(), response);
        assert!(decode::<RequestBody>(&[13, 0, 1, 0]).is_err());
        assert!(decode::<ResponseBody>(&[13, 0, 0]).is_err());
    }

    #[test]
    fn trailing_bytes_are_refused() {
        let mut bytes = encode(&RequestBody::Ping).unwrap();
        assert_eq!(decode::<RequestBody>(&bytes).unwrap(), RequestBody::Ping);
        bytes.push(0);
        assert!(matches!(
            decode::<RequestBody>(&bytes),
            Err(WireError::Trailing(1))
        ));
    }
}
