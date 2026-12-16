//! Every cap in one place. Input is hostile; each of these bounds what a
//! document can make this process allocate, read or wait for.

use std::time::Duration;

/// Bytes read from a file or accepted as input.
pub const INPUT: u64 = 64 << 20;
/// Longest image side and total pixels a decoder may produce.
pub const SIDE: u32 = 16_384;
pub const PIXELS: u64 = 64_000_000;
/// Decoder working memory.
pub const ALLOC: u64 = 768 << 20;
/// Pixels kept per side once decoded; a terminal cannot show more.
pub const KEEP: u32 = 2400;
/// Pages, sheets and slides listed from one document.
pub const PAGES: usize = 200;
/// Decompressed bytes of one zip member, of all members read, and member count.
pub const MEMBER: u64 = 16 << 20;
pub const UNZIPPED: u64 = 64 << 20;
pub const ENTRIES: usize = 10_000;
/// Nesting of json, xml and markdown.
pub const DEPTH: usize = 64;
/// Rows kept from text-like documents, and characters kept from one line.
pub const ROWS: usize = 20_000;
pub const LINE: usize = 2_000;
/// Characters of one logical line that are wrapped; the rest is dropped.
pub const WRAP: usize = 20_000;
/// Tree nodes kept from a json document.
pub const NODES: usize = 20_000;
/// Table size.
pub const COLS: usize = 64;
pub const CELL: usize = 40;
/// Bytes shown as hex.
pub const HEX: usize = 64 << 10;
/// Frames pulled from a video.
#[cfg(feature = "video")]
pub const FRAMES: usize = 8;
/// An in-process renderer, and a helper program.
pub const RENDER: Duration = Duration::from_secs(20);
#[cfg(any(feature = "video", feature = "page"))]
pub const HELPER: Duration = Duration::from_secs(30);
/// Largest file a helper program may leave behind.
#[cfg(any(feature = "video", feature = "page"))]
pub const OUTPUT: u64 = 32 << 20;
