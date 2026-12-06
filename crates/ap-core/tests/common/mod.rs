//! Shared harness for the invariant suites: an allocation-capped global allocator and raw
//! builders for malformed binary inputs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Largest single allocation these test binaries allow. A parser that asks for more is trusting a
/// size field from its input, so the request fails (and the process aborts with
/// `memory allocation of N bytes failed`) instead of reaching the OS.
pub const MAX_ALLOC: usize = 1 << 30;

pub struct CappedAlloc;

thread_local! {
    static LARGEST_REQUEST: Cell<usize> = const { Cell::new(0) };
    static TOTAL_REQUESTED: Cell<usize> = const { Cell::new(0) };
}

fn note_request(size: usize) -> bool {
    LARGEST_REQUEST.with(|c| c.set(c.get().max(size)));
    TOTAL_REQUESTED.with(|c| c.set(c.get().saturating_add(size)));
    size <= MAX_ALLOC
}

/// Run `f` and return the largest single allocation it requested on this thread, granted or not.
pub fn largest_allocation<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let prev = LARGEST_REQUEST.with(|c| c.replace(0));
    let out = f();
    let largest = LARGEST_REQUEST.with(|c| c.replace(prev));
    (out, largest)
}

/// Run `f` and return the sum of every allocation size it requested on this thread.
pub fn total_allocation<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let prev = TOTAL_REQUESTED.with(|c| c.replace(0));
    let out = f();
    let total = TOTAL_REQUESTED.with(|c| c.replace(prev));
    (out, total)
}

unsafe impl GlobalAlloc for CappedAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !note_request(layout.size()) {
            return std::ptr::null_mut();
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !note_request(layout.size()) {
            return std::ptr::null_mut();
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !note_request(new_size) {
            return std::ptr::null_mut();
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Run `f`, turning a panic into `Err(message)` so a sweep can report every failing input.
pub fn no_panic<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let res = catch_unwind(AssertUnwindSafe(f));
    std::panic::set_hook(prev);
    res.map_err(|e| {
        e.downcast_ref::<String>()
            .cloned()
            .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "<non-string panic>".into())
    })
}

pub struct RawBlock {
    pub uncompressed_size: u32,
    pub compressed_size: u32,
    pub flags: u16,
}

pub struct RawNode<'a> {
    pub offset: u64,
    pub size: u64,
    pub path: &'a str,
}

/// Encode a UnityFS v6 bundle with an uncompressed, inline blocks-info section, taking every
/// count and size verbatim so callers can lie about them.
pub fn raw_unityfs(
    block_count: u32,
    blocks: &[RawBlock],
    node_count: u32,
    nodes: &[RawNode<'_>],
    payload: &[u8],
) -> Vec<u8> {
    raw_unityfs_layout(block_count, blocks, node_count, nodes, payload, false)
}

/// `raw_unityfs`, optionally placing the blocks-info section at the end of the file (flag 0x80).
pub fn raw_unityfs_layout(
    block_count: u32,
    blocks: &[RawBlock],
    node_count: u32,
    nodes: &[RawNode<'_>],
    payload: &[u8],
    info_at_end: bool,
) -> Vec<u8> {
    let mut info = vec![0u8; 16];
    info.extend_from_slice(&block_count.to_be_bytes());
    for b in blocks {
        info.extend_from_slice(&b.uncompressed_size.to_be_bytes());
        info.extend_from_slice(&b.compressed_size.to_be_bytes());
        info.extend_from_slice(&b.flags.to_be_bytes());
    }
    info.extend_from_slice(&node_count.to_be_bytes());
    for n in nodes {
        info.extend_from_slice(&n.offset.to_be_bytes());
        info.extend_from_slice(&n.size.to_be_bytes());
        info.extend_from_slice(&4u32.to_be_bytes());
        info.extend_from_slice(n.path.as_bytes());
        info.push(0);
    }

    let mut head = Vec::new();
    head.extend_from_slice(b"UnityFS\0");
    head.extend_from_slice(&6u32.to_be_bytes());
    head.extend_from_slice(b"5.x.x\0");
    head.extend_from_slice(b"2022.3.0f1\0");
    let size_pos = head.len();
    head.extend_from_slice(&0u64.to_be_bytes());
    head.extend_from_slice(&(info.len() as u32).to_be_bytes());
    head.extend_from_slice(&(info.len() as u32).to_be_bytes());
    if info_at_end {
        head.extend_from_slice(&0x80u32.to_be_bytes());
        head.extend_from_slice(payload);
        head.extend_from_slice(&info);
    } else {
        head.extend_from_slice(&0u32.to_be_bytes());
        head.extend_from_slice(&info);
        head.extend_from_slice(payload);
    }
    let total = head.len() as u64;
    head[size_pos..size_pos + 8].copy_from_slice(&total.to_be_bytes());
    head
}

/// One LZ4 block holding `data` as a single literal run.
pub fn lz4_literals(data: &[u8]) -> Vec<u8> {
    assert!(data.len() < 15);
    let mut out = vec![(data.len() as u8) << 4];
    out.extend_from_slice(data);
    out
}
