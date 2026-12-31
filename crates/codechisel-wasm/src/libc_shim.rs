//! The C symbols tree-sitter 0.25 and its grammars link against on `wasm32-unknown-unknown`,
//! which has no libc. Allocation forwards to Rust's global allocator; `mem*` comes from
//! `compiler_builtins`. The stdio functions are stubs: tree-sitter only prints from debug
//! APIs (loggers, dot graphs, S-expressions) that CodeChisel never calls.

use std::alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc as grow};
use std::ffi::{c_char, c_int, c_long, c_void};
use std::ptr::null_mut;

/// Size prefix stored before each block. 16 bytes keeps C's `max_align_t` alignment.
const HEADER: usize = 16;

fn block_layout(size: usize) -> Option<Layout> {
    Layout::from_size_align(size.checked_add(HEADER)?, HEADER).ok()
}

/// # Safety
/// `base` must be null or a fresh allocation of `block_layout(size)`.
unsafe fn into_user_ptr(base: *mut u8, size: usize) -> *mut c_void {
    if base.is_null() {
        return null_mut();
    }
    unsafe {
        base.cast::<usize>().write(size);
        base.add(HEADER).cast()
    }
}

/// # Safety
/// `ptr` must come from this module's `malloc`, `calloc`, or `realloc`.
unsafe fn block_of(ptr: *mut c_void) -> (*mut u8, Layout) {
    unsafe {
        let base = ptr.cast::<u8>().sub(HEADER);
        let size = base.cast::<usize>().read();
        (
            base,
            block_layout(size).expect("layout was valid at allocation"),
        )
    }
}

#[unsafe(no_mangle)]
extern "C" fn malloc(size: usize) -> *mut c_void {
    match block_layout(size) {
        Some(layout) => unsafe { into_user_ptr(alloc(layout), size) },
        None => null_mut(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return null_mut();
    };
    match block_layout(total) {
        Some(layout) => unsafe { into_user_ptr(alloc_zeroed(layout), total) },
        None => null_mut(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    if ptr.is_null() {
        return malloc(size);
    }
    let Some(new_layout) = block_layout(size) else {
        return null_mut();
    };
    unsafe {
        let (base, old_layout) = block_of(ptr);
        into_user_ptr(grow(base, old_layout, new_layout.size()), size)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn free(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe {
            let (base, layout) = block_of(ptr);
            dealloc(base, layout);
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn abort() -> ! {
    core::arch::wasm32::unreachable()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn strncmp(left: *const c_char, right: *const c_char, n: usize) -> c_int {
    for i in 0..n {
        let (l, r) = unsafe { (*left.add(i) as u8, *right.add(i) as u8) };
        if l != r || l == 0 {
            return c_int::from(l) - c_int::from(r);
        }
    }
    0
}

/// Needed by the C# grammar's external scanner.
#[unsafe(no_mangle)]
unsafe extern "C" fn strcmp(left: *const c_char, right: *const c_char) -> c_int {
    unsafe { strncmp(left, right, usize::MAX) }
}

#[unsafe(no_mangle)]
extern "C" fn iswalpha(wc: u32) -> c_int {
    c_int::from(char::from_u32(wc).is_some_and(char::is_alphabetic))
}

/// Needed by the Kotlin grammar's external scanner.
#[unsafe(no_mangle)]
extern "C" fn iswalnum(wc: u32) -> c_int {
    c_int::from(char::from_u32(wc).is_some_and(char::is_alphanumeric))
}

#[unsafe(no_mangle)]
extern "C" fn iswdigit(wc: u32) -> c_int {
    c_int::from(char::from_u32(wc).is_some_and(|c| c.is_ascii_digit()))
}

#[unsafe(no_mangle)]
extern "C" fn iswspace(wc: u32) -> c_int {
    c_int::from(char::from_u32(wc).is_some_and(char::is_whitespace))
}

/// Parse timeouts are never set, so a constant clock is enough.
#[unsafe(no_mangle)]
extern "C" fn clock() -> c_long {
    0
}

#[unsafe(no_mangle)]
extern "C" fn fdopen(_fd: c_int, _mode: *const c_char) -> *mut c_void {
    null_mut()
}

#[unsafe(no_mangle)]
extern "C" fn fclose(_stream: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
extern "C" fn fputc(c: c_int, _stream: *mut c_void) -> c_int {
    c
}

#[unsafe(no_mangle)]
extern "C" fn fputs(_s: *const c_char, _stream: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
extern "C" fn fwrite(
    _ptr: *const c_void,
    _size: usize,
    nmemb: usize,
    _stream: *mut c_void,
) -> usize {
    nmemb
}

#[unsafe(no_mangle)]
extern "C" fn fflush(_stream: *mut c_void) -> c_int {
    0
}

// On wasm32 a C variadic call passes a pointer to its argument area as one trailing
// parameter, so these fixed signatures match what clang emits for the `...` prototypes.

#[unsafe(no_mangle)]
extern "C" fn fprintf(_stream: *mut c_void, _format: *const c_char, _args: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn snprintf(
    buffer: *mut c_char,
    size: usize,
    _format: *const c_char,
    _args: *mut c_void,
) -> c_int {
    if size > 0 && !buffer.is_null() {
        unsafe { buffer.write(0) };
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn vsnprintf(
    buffer: *mut c_char,
    size: usize,
    format: *const c_char,
    args: *mut c_void,
) -> c_int {
    unsafe { snprintf(buffer, size, format, args) }
}
