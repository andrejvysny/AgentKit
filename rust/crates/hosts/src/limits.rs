//! Bounds of the hosts context. Every request and every answer that can
//! grow with what the host holds is bounded by one of these.

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// Longest command text, in bytes.
pub const COMMAND_MAX_BYTES: usize = 64 * 1024;
/// Command timeout when the caller gives none.
pub const EXEC_TIMEOUT_DEFAULT_MS: u64 = 120_000;
/// Longest command timeout.
pub const EXEC_TIMEOUT_MAX_MS: u64 = 3_600_000;
/// Most output bytes one observe returns.
pub const OBSERVE_CHUNK_MAX_BYTES: u64 = MIB;
/// Most bytes one read returns, and the largest file a read accepts.
pub const READ_FILE_MAX_BYTES: u64 = 10 * MIB;
/// Largest file one write sends.
pub const WRITE_FILE_MAX_BYTES: u64 = 5 * MIB;
/// Most entries one listing returns.
pub const LIST_MAX_ENTRIES: u32 = 500;
/// Most paths one find returns.
pub const FIND_MAX_RESULTS: u32 = 1000;
/// Most matches one search returns.
pub const SEARCH_MAX_MATCHES: u32 = 500;
/// Longest line text a search match carries, in bytes; longer lines are cut.
pub const SEARCH_LINE_MAX_BYTES: usize = 512;
/// Longest find glob or search string, in bytes.
pub const PATTERN_MAX_BYTES: usize = 1024;
/// Longest a cached session may sit unused before it is closed and
/// reopened instead of reused: a network may drop an idle connection without
/// telling either end.
pub const SESSION_IDLE_MAX_MS: i64 = 120_000;
