//! Reference Rust guest for nuomi editor plugins (ADR-0032 R4-6).
//!
//! Implements the hook ABI with a **real transform**: parses the host frame
//! (`{ "hook", "payload" }`), appends a provenance line to every hover
//! content block when the hook is `transform-hover`, and returns the updated
//! frame JSON. Demonstrates:
//! - the wasm multi-value return the host expects
//!   (`hook(ptr, len) -> (out_ptr, out_len)`) — this exact signature is what
//!   the conditional contract test in `editor_plugin.rs` verifies against
//!   the wasmtime host;
//! - `serde_json` on `no_std + alloc` (the wasm32 target needs no target std
//!   component — core/alloc ship with the toolchain);
//! - a bump allocator serving both the host-facing `alloc` (input buffer)
//!   and guest-side JSON output.
//!
//! Memory model note: the host creates a fresh `Store` per call, so the
//! module's memory (and this bump state) starts clean every call — a single
//! sequential bump with no reclamation is correct and cannot collide.
//!
//! Build:
//! ```text
//! rustup target add wasm32-unknown-unknown
//! cargo build --target wasm32-unknown-unknown --release
//! ```
//! The artifact lands at
//! `target/wasm32-unknown-unknown/release/editor_hover_example_guest.wasm`.

#![no_std]

extern crate alloc;

use alloc::alloc::{GlobalAlloc, Layout};
use alloc::format;
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use core::slice;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Bump allocator over a static arena. The host allocates the input buffer
// here first (via the exported `alloc`), then the hook allocates the output
// region from the same stream — sequential, non-overlapping, reset per call.
// ---------------------------------------------------------------------------

const ARENA_SIZE: usize = 128 * 1024;

struct Bump(UnsafeCell<BumpInner>);

struct BumpInner {
    arena: [u8; ARENA_SIZE],
    used: usize,
}

unsafe impl Sync for Bump {}

static ARENA: Bump = Bump(UnsafeCell::new(BumpInner {
    arena: [0u8; ARENA_SIZE],
    used: 0,
}));

struct BumpAlloc;

unsafe impl GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let bump = &mut *ARENA.0.get();
        let align = layout.align().max(1);
        let aligned = (bump.used + align - 1) / align * align;
        if aligned + layout.size() > ARENA_SIZE {
            return core::ptr::null_mut();
        }
        bump.used = aligned + layout.size();
        bump.arena.as_mut_ptr().add(aligned)
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {
        // Sequential bump with per-call reset: no reclamation needed.
    }
}

#[global_allocator]
static ALLOCATOR: BumpAlloc = BumpAlloc;

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    // A guest panic degrades to "no answer" on the host side (fuel/trap
    // path). no_std has no other option than halting.
    loop {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// Host ABI: alloc / dealloc / hook (wasm multi-value return).
// ---------------------------------------------------------------------------

/// Host calls this to reserve the input buffer, then writes the frame JSON
/// at the returned pointer. Input and output come from the same bump stream,
/// so they can never overlap within one call.
#[no_mangle]
pub extern "C" fn alloc(len: i32) -> i32 {
    if len <= 0 || len as usize > ARENA_SIZE {
        return -1;
    }
    let ptr = unsafe { ALLOCATOR.alloc(Layout::from_size_align(len as usize, 1).unwrap()) };
    if ptr.is_null() {
        return -1;
    }
    ptr as i32
}

/// Example-grade no-op: the bump stream resets with the per-call Store.
#[no_mangle]
pub extern "C" fn dealloc(_ptr: i32, _len: i32) {}

/// The hook entry point the host calls via
/// `get_typed_func::<(i32, i32), (i32, i32)>`. The tuple return compiles to a
/// wasm multi-value return — this is the exact form the host expects.
#[no_mangle]
pub extern "C" fn hook(ptr: i32, len: i32) -> (i32, i32) {
    if ptr < 0 || len <= 0 || len as usize > ARENA_SIZE {
        return (-1, 0);
    }
    let frame_bytes = unsafe { slice::from_raw_parts(ptr as usize as *const u8, len as usize) };
    let Ok(frame_str) = core::str::from_utf8(frame_bytes) else {
        return (-1, 0);
    };
    let Some(transformed) = transform(frame_str) else {
        return (-1, 0);
    };

    let bytes = transformed.into_bytes();
    let out_ptr = unsafe { ALLOCATOR.alloc(Layout::from_size_align(bytes.len().max(1), 1).unwrap()) };
    if out_ptr.is_null() {
        return (-1, 0);
    }
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, bytes.len());
    }
    (out_ptr as i32, bytes.len() as i32)
}

fn transform(frame_str: &str) -> Option<String> {
    let frame: Value = serde_json::from_str(frame_str).ok()?;
    if frame.get("hook").and_then(Value::as_str) != Some("transform-hover") {
        // Non-hover hooks pass through untouched.
        return Some(serde_json::to_string(&frame).ok()?);
    }

    let mut frame = frame;
    let payload = frame.get_mut("payload")?;
    let contents = payload.get_mut("contents")?.as_array_mut()?;
    for item in contents.iter_mut() {
        if let Some(text) = item.as_str() {
            *item = Value::String(format!("{text}\n\n---\n*enhanced by rust-guest*"));
        }
    }
    serde_json::to_string(&frame).ok()
}
