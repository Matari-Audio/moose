//! Scoped Windows Vectored Exception Handler (VEH), exact RVA computation, and
//! zero-allocation emergency crash writer.
//!
//! Safety guarantees:
//! - On Windows, `acquire_veh` precomputes this DLL's `[module_base, module_end)` virtual
//!   address range from its PE `SizeOfImage` header on a cold lifecycle thread. The callback
//!   always returns `EXCEPTION_CONTINUE_SEARCH`, and ignores non-fatal exceptions (C++ EH, CLR,
//!   debugger breakpoints, `SetThreadName`) and faults that are neither in our module nor in a
//!   call we made. We never hijack the host DAW or peer plugins.
//! - Inside the VEH callback, zero Rust heap allocations, zero mutex locks, and zero
//!   large stack buffers are used: only raw Win32 `CreateFileW`/`WriteFile`/`FlushFileBuffers`
//!   against pre-prepared static buffers.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{ReportKind, SCHEMA_VERSION};

/// Maximum UTF-8 bytes captured for the crashing thread's OS name.
pub const MAX_THREAD_NAME_BYTES: usize = 64;
/// Maximum number of in-module caller return-address RVAs captured per crash.
pub const MAX_CALLER_RVAS: usize = 16;
/// Maximum number of named stack frames in one report.
pub const MAX_STACK_FRAMES: usize = 32;
/// Extension of a crash file whose fault may still be handled. See [`candidate_pending`].
pub(crate) const CANDIDATE_EXTENSION: &str = "candidate";
/// Maximum stack bytes scanned upward from the faulting stack pointer when searching for
/// in-module return addresses (32 KiB = 4,096 pointer slots on 64-bit targets).
pub(crate) const MAX_STACK_SCAN_BYTES: usize = 32 * 1024;
/// Hard bound on frame-pointer chain hops inside a crash handler.
#[cfg(any(
    all(target_os = "windows", not(miri)),
    all(unix, not(target_os = "linux"), not(miri))
))]
const MAX_FP_WALK_HOPS: usize = 64;

// A fault outside our module, in a call we made (a graphics driver, the C runtime), is often ours
// to explain, but the code that raised it may also handle it. Its report is saved as a candidate.
// The candidate stands if the process dies. It is withdrawn when the same thread finishes a later
// call, which shows that the fault was handled.

/// How many threads can be inside a plugin call at once and still be recognised.
const MAX_CALLING_THREADS: usize = 64;
/// The threads inside a plugin call; 0 marks a free place. A crash handler reads this and not the
/// thread-local below: the first read of a thread-local on a thread of the host may allocate.
static CALLING_THREADS: [AtomicUsize; MAX_CALLING_THREADS] =
    [const { AtomicUsize::new(0) }; MAX_CALLING_THREADS];

thread_local! {
    /// How many plugin calls (host callback, audio block, UI frame, job) this thread is inside,
    /// and its place in [`CALLING_THREADS`].
    static CALL: Cell<(u32, usize)> = const { Cell::new((0, MAX_CALLING_THREADS)) };
}
/// Whether crash handlers may write. Follows the user's choice to send reports.
static REPORTS_ALLOWED: AtomicBool = AtomicBool::new(true);
/// The thread that raised the saved candidate; 0 when there is none.
static CANDIDATE_THREAD: AtomicUsize = AtomicUsize::new(0);
static CANDIDATE_HANDLED: AtomicBool = AtomicBool::new(false);

/// Wait-free: a thread-local counter, and for the outermost call a bounded search for a place.
#[inline]
pub(crate) fn enter_plugin_call() {
    let (depth, place) = CALL.get();
    let place = if depth == 0 { take_place() } else { place };
    CALL.set((depth.saturating_add(1), place));
}

fn take_place() -> usize {
    let thread = current_thread();
    CALLING_THREADS
        .iter()
        .position(|slot| {
            slot.load(Ordering::Relaxed) == 0
                && slot
                    .compare_exchange(0, thread, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
        })
        .unwrap_or(MAX_CALLING_THREADS)
}

/// Whether the calling thread is inside a plugin call. For crash handlers: it only reads atomics.
#[cfg(not(miri))]
fn in_plugin_call() -> bool {
    let thread = current_thread();
    CALLING_THREADS
        .iter()
        .any(|slot| slot.load(Ordering::Acquire) == thread)
}

/// Turns the crash handlers on or off when the user's choice changes.
pub(crate) fn allow_reports(allowed: bool) {
    REPORTS_ALLOWED.store(allowed, Ordering::Release);
}

#[cfg(not(miri))]
fn reports_allowed() -> bool {
    REPORTS_ALLOWED.load(Ordering::Acquire)
}

/// Marks plugin work on a thread of ours, such as a job.
pub(crate) struct PluginCall(());

impl PluginCall {
    #[inline]
    pub(crate) fn enter() -> Self {
        enter_plugin_call();
        Self(())
    }
}

impl Drop for PluginCall {
    #[inline]
    fn drop(&mut self) {
        leave_plugin_call();
    }
}

/// Wait-free: one thread-local counter and up to two atomics.
#[inline]
pub(crate) fn leave_plugin_call() {
    let (depth, place) = CALL.get();
    let depth = depth.saturating_sub(1);
    CALL.set((depth, place));
    if depth == 0
        && let Some(slot) = CALLING_THREADS.get(place)
    {
        slot.store(0, Ordering::Release);
    }
    if CANDIDATE_THREAD.load(Ordering::Relaxed) != 0 {
        note_candidate_thread_returned();
    }
}

#[cold]
fn note_candidate_thread_returned() {
    if CANDIDATE_THREAD.load(Ordering::Acquire) == current_thread() {
        CANDIDATE_HANDLED.store(true, Ordering::Release);
        super::watchdog::wake_now();
    }
}

/// Whether a candidate is saved and neither confirmed nor withdrawn. Only one is kept.
#[cfg(not(miri))]
pub(crate) fn candidate_pending() -> bool {
    CANDIDATE_THREAD.load(Ordering::Acquire) != 0
}

#[cfg(not(miri))]
pub(crate) fn take_handled_candidate() -> bool {
    CANDIDATE_HANDLED.swap(false, Ordering::AcqRel)
}

#[cfg(all(test, not(miri)))]
pub(crate) fn mark_candidate_of_this_thread() {
    CANDIDATE_THREAD.store(current_thread(), Ordering::Release);
}

/// After the handled candidate's file is gone.
#[cfg(not(miri))]
pub(crate) fn allow_next_candidate() {
    CANDIDATE_THREAD.store(0, Ordering::Release);
}

/// A non-zero id of the calling thread, readable in a crash handler.
#[allow(clippy::cast_possible_truncation)]
fn current_thread() -> usize {
    #[cfg(all(unix, not(miri)))]
    {
        // SAFETY: no preconditions; it reads the thread pointer.
        unsafe { libc::pthread_self() as usize }
    }
    #[cfg(all(windows, not(miri)))]
    {
        // SAFETY: no preconditions; it reads the thread block.
        unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() as usize }
    }
    #[cfg(any(miri, not(any(unix, windows))))]
    {
        0
    }
}

/// Windows `STATUS_ACCESS_VIOLATION` (`0xC0000005`).
pub const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
/// Windows `STATUS_IN_PAGE_ERROR` (`0xC0000006`).
pub const STATUS_IN_PAGE_ERROR: u32 = 0xC000_0006;
/// Windows `STATUS_ILLEGAL_INSTRUCTION` (`0xC000001D`).
pub const STATUS_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
/// Windows `STATUS_NONCONTINUABLE_EXCEPTION` (`0xC0000025`).
pub const STATUS_NONCONTINUABLE_EXCEPTION: u32 = 0xC000_0025;
/// Windows `STATUS_ARRAY_BOUNDS_EXCEEDED` (`0xC000008C`).
pub const STATUS_ARRAY_BOUNDS_EXCEEDED: u32 = 0xC000_008C;
/// Windows `STATUS_INTEGER_DIVIDE_BY_ZERO` (`0xC0000094`).
pub const STATUS_INTEGER_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
/// Windows `STATUS_PRIVILEGED_INSTRUCTION` (`0xC0000096`).
pub const STATUS_PRIVILEGED_INSTRUCTION: u32 = 0xC000_0096;
/// Windows `STATUS_STACK_OVERFLOW` (`0xC00000FD`).
pub const STATUS_STACK_OVERFLOW: u32 = 0xC000_00FD;
/// Windows `STATUS_HEAP_CORRUPTION` (`0xC0000374`).
pub const STATUS_HEAP_CORRUPTION: u32 = 0xC000_0374;
/// Windows `STATUS_STACK_BUFFER_OVERRUN` (`0xC0000409`).
pub const STATUS_STACK_BUFFER_OVERRUN: u32 = 0xC000_0409;

/// Returns `true` only for fatal native machine exceptions worth capturing.
///
/// Explicitly returns `false` for C++ (`0xE06D7363`), CLR (`0xE0434352`),
/// `SetThreadName` (`0x406D1388`), debugger breakpoints (`0x80000003`),
/// single-step (`0x80000004`), and guard-page (`0x80000001`) notifications.
#[must_use]
pub const fn is_fatal_exception_code(code: u32) -> bool {
    matches!(
        code,
        STATUS_ACCESS_VIOLATION
            | STATUS_IN_PAGE_ERROR
            | STATUS_ILLEGAL_INSTRUCTION
            | STATUS_NONCONTINUABLE_EXCEPTION
            | STATUS_ARRAY_BOUNDS_EXCEEDED
            | STATUS_INTEGER_DIVIDE_BY_ZERO
            | STATUS_PRIVILEGED_INSTRUCTION
            | STATUS_STACK_OVERFLOW
            | STATUS_HEAP_CORRUPTION
            | STATUS_STACK_BUFFER_OVERRUN
    )
}

/// Human-readable Win32 exception name for a fatal NTSTATUS code.
#[must_use]
pub const fn exception_code_name(code: u32) -> &'static str {
    match code {
        STATUS_ACCESS_VIOLATION => "STATUS_ACCESS_VIOLATION",
        STATUS_IN_PAGE_ERROR => "STATUS_IN_PAGE_ERROR",
        STATUS_ILLEGAL_INSTRUCTION => "STATUS_ILLEGAL_INSTRUCTION",
        STATUS_NONCONTINUABLE_EXCEPTION => "STATUS_NONCONTINUABLE_EXCEPTION",
        STATUS_ARRAY_BOUNDS_EXCEEDED => "STATUS_ARRAY_BOUNDS_EXCEEDED",
        STATUS_INTEGER_DIVIDE_BY_ZERO => "STATUS_INTEGER_DIVIDE_BY_ZERO",
        STATUS_PRIVILEGED_INSTRUCTION => "STATUS_PRIVILEGED_INSTRUCTION",
        STATUS_STACK_OVERFLOW => "STATUS_STACK_OVERFLOW",
        STATUS_HEAP_CORRUPTION => "STATUS_HEAP_CORRUPTION",
        STATUS_STACK_BUFFER_OVERRUN => "STATUS_STACK_BUFFER_OVERRUN",
        _ => "UNKNOWN_EXCEPTION",
    }
}

/// The exception name, with what the faulting instruction tried to do (`ExceptionInformation[0]`).
#[cfg(target_os = "windows")]
#[must_use]
pub(crate) const fn access_fault_name(code: u32, access: Option<usize>) -> &'static str {
    match (code, access) {
        (STATUS_ACCESS_VIOLATION, Some(0)) => "STATUS_ACCESS_VIOLATION (read)",
        (STATUS_ACCESS_VIOLATION, Some(1)) => "STATUS_ACCESS_VIOLATION (write)",
        (STATUS_ACCESS_VIOLATION, Some(8)) => "STATUS_ACCESS_VIOLATION (execute)",
        _ => exception_code_name(code),
    }
}

/// Computes the Relative Virtual Address (`fault_address - module_base`) for PDB
/// symbolization (`llvm-symbolizer` / `cdb` / `addr2line`).
///
/// Returns `None` if `module_base == 0` or `fault_address < module_base`.
#[must_use]
pub const fn compute_rva(fault_address: u64, module_base: u64) -> Option<u64> {
    if module_base == 0 {
        return None;
    }
    fault_address.checked_sub(module_base)
}

/// Guard predicate verifying that a faulting address belongs strictly to this plugin DLL.
#[must_use]
pub const fn belongs_to_own_module(own_module: usize, fault_module: usize) -> bool {
    own_module != 0 && own_module == fault_module
}

/// Lock-free address range check verifying `fault_addr` falls within `[module_base, module_end)`.
#[must_use]
pub const fn address_in_module_range(
    fault_addr: usize,
    module_base: usize,
    module_end: usize,
) -> bool {
    module_base != 0
        && module_end > module_base
        && fault_addr >= module_base
        && fault_addr < module_end
}

/// Parses `OptionalHeader.SizeOfImage` from an in-memory PE/PE32+ image header buffer.
///
/// Used at cold `acquire_veh()` time to precompute `[module_base, module_end)` so the VEH
/// callback itself never calls `GetModuleHandleExW` (which acquires the Windows loader lock).
#[must_use]
pub fn parse_pe_size_of_image(header_bytes: &[u8]) -> Option<usize> {
    if header_bytes.len() < 0x40 || header_bytes[0] != b'M' || header_bytes[1] != b'Z' {
        return None;
    }
    let e_lfanew = u32::from_le_bytes(header_bytes[0x3C..0x40].try_into().ok()?) as usize;
    // NT signature (4) + IMAGE_FILE_HEADER (20) + OptionalHeader offset 56 (`SizeOfImage` u32,
    // identical offset 0x38 in both PE32 and PE32+).
    let size_off = e_lfanew.checked_add(4 + 20 + 56)?;
    if size_off.checked_add(4)? > header_bytes.len() {
        return None;
    }
    if &header_bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return None;
    }
    let size_of_image =
        u32::from_le_bytes(header_bytes[size_off..size_off + 4].try_into().ok()?) as usize;
    (size_of_image >= 0x1000).then_some(size_of_image)
}

/// Parses the relative virtual address span `[exec_lo, exec_hi)` covering all executable
/// (`IMAGE_SCN_MEM_EXECUTE`) sections in an in-memory PE/PE32+ header buffer.
///
/// Precomputed at cold `acquire_veh()` time so stack scanning filters out pointers to
/// static data (`.rdata`/`.data`/vtables) and records only executable code addresses.
#[must_use]
pub fn parse_pe_exec_range(header_bytes: &[u8]) -> Option<(usize, usize)> {
    const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    const SECTION_HEADER_LEN: usize = 40;

    if header_bytes.len() < 0x40 || header_bytes[0] != b'M' || header_bytes[1] != b'Z' {
        return None;
    }
    let e_lfanew = u32::from_le_bytes(header_bytes[0x3C..0x40].try_into().ok()?) as usize;
    let file_hdr = e_lfanew.checked_add(4)?;
    if file_hdr.checked_add(20)? > header_bytes.len()
        || &header_bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0"
    {
        return None;
    }
    let num_sections = usize::from(u16::from_le_bytes(
        header_bytes[file_hdr + 2..file_hdr + 4].try_into().ok()?,
    ));
    let opt_hdr_size = usize::from(u16::from_le_bytes(
        header_bytes[file_hdr + 16..file_hdr + 18].try_into().ok()?,
    ));
    let sections_off = file_hdr.checked_add(20)?.checked_add(opt_hdr_size)?;

    let mut exec_lo = usize::MAX;
    let mut exec_hi = 0usize;
    for i in 0..num_sections {
        let Some(sec) = i
            .checked_mul(SECTION_HEADER_LEN)
            .and_then(|off| sections_off.checked_add(off))
        else {
            break;
        };
        let Some(sec_end) = sec.checked_add(SECTION_HEADER_LEN) else {
            break;
        };
        if sec_end > header_bytes.len() {
            break;
        }
        let virtual_size =
            u32::from_le_bytes(header_bytes[sec + 8..sec + 12].try_into().ok()?) as usize;
        let virtual_addr =
            u32::from_le_bytes(header_bytes[sec + 12..sec + 16].try_into().ok()?) as usize;
        let raw_size =
            u32::from_le_bytes(header_bytes[sec + 16..sec + 20].try_into().ok()?) as usize;
        let characteristics = u32::from_le_bytes(header_bytes[sec + 36..sec + 40].try_into().ok()?);
        if (characteristics & IMAGE_SCN_MEM_EXECUTE) != 0 {
            let span = virtual_size.max(raw_size);
            if span > 0 {
                exec_lo = exec_lo.min(virtual_addr);
                exec_hi = exec_hi.max(virtual_addr.saturating_add(span));
            }
        }
    }
    (exec_lo < exec_hi).then_some((exec_lo, exec_hi))
}

/// Encodes a UTF-16 slice into a fixed UTF-8 byte buffer with zero heap allocation,
/// replacing unpaired surrogates with U+FFFD and truncating cleanly on UTF-8 character
/// boundaries. Returns the number of valid UTF-8 bytes written.
#[cfg(any(target_os = "windows", test))]
#[must_use]
pub(crate) fn encode_utf16_into_utf8(units: &[u16], out: &mut [u8]) -> usize {
    let mut len = 0usize;
    for decoded in char::decode_utf16(units.iter().copied()) {
        let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut tmp = [0u8; 4];
        let encoded = ch.encode_utf8(&mut tmp).as_bytes();
        if len.saturating_add(encoded.len()) > out.len() {
            break;
        }
        out[len..len + encoded.len()].copy_from_slice(encoded);
        len += encoded.len();
    }
    len
}

/// Computes the strictly aligned, bounded stack scan interval `[scan_lo, scan_hi)` inside a
/// known-readable stack region `[readable_low, stack_base)`.
///
/// Returns `None` when the stack bounds are invalid or `rsp` lies outside the readable stack
/// (unless `allow_below_readable_low` is set for stack-overflow faults, in which case scanning
/// clamps safely to `readable_low` and never touches uncommitted or guard pages).
#[must_use]
pub fn validated_stack_scan_range(
    rsp: usize,
    readable_low: usize,
    stack_base: usize,
    allow_below_readable_low: bool,
) -> Option<(usize, usize)> {
    if readable_low == 0 || stack_base <= readable_low || rsp == 0 || rsp >= stack_base {
        return None;
    }
    let start = if rsp < readable_low {
        if !allow_below_readable_low {
            return None;
        }
        readable_low
    } else {
        rsp
    };
    let align = std::mem::size_of::<usize>();
    let mask = align - 1;
    let scan_lo = start.checked_add(mask)? & !mask;
    let scan_hi = stack_base.min(scan_lo.saturating_add(MAX_STACK_SCAN_BYTES)) & !mask;
    (scan_lo < scan_hi).then_some((scan_lo, scan_hi))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn push_caller_rva(
    addr: usize,
    module_base: usize,
    exec_base: usize,
    exec_end: usize,
    fault_address: usize,
    out: &mut [u64],
    count: &mut usize,
    skip_prefix_len: usize,
) {
    if *count >= out.len() || addr == fault_address {
        return;
    }
    if !address_in_module_range(addr, exec_base, exec_end) {
        return;
    }
    let Some(rva) = compute_rva(addr as u64, module_base as u64) else {
        return;
    };
    if skip_prefix_len > 0 && out[..skip_prefix_len.min(*count)].contains(&rva) {
        return;
    }
    if *count > 0 && out[*count - 1] == rva {
        return;
    }
    out[*count] = rva;
    *count += 1;
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn append_caller_rvas_from_iter(
    slots: impl IntoIterator<Item = usize>,
    module_base: usize,
    exec_base: usize,
    exec_end: usize,
    fault_address: usize,
    out: &mut [u64],
    count: &mut usize,
    skip_prefix_len: usize,
) {
    for slot in slots {
        if *count >= out.len() {
            break;
        }
        push_caller_rva(
            slot,
            module_base,
            exec_base,
            exec_end,
            fault_address,
            out,
            count,
            skip_prefix_len,
        );
    }
}

/// Filters candidate return addresses (direct registers such as `lr` plus raw stack slots)
/// into bounded in-module caller RVAs without heap allocation.
///
/// Consecutive identical RVAs are collapsed so deep recursion leaves room for outer callers,
/// and exact duplicates of `fault_address` are skipped.
#[must_use]
pub fn collect_caller_rvas_from_slots(
    slots: &[usize],
    extra_candidates: &[usize],
    module_base: usize,
    exec_base: usize,
    exec_end: usize,
    fault_address: usize,
    out: &mut [u64],
) -> usize {
    let mut count = 0usize;
    append_caller_rvas_from_iter(
        extra_candidates.iter().copied(),
        module_base,
        exec_base,
        exec_end,
        fault_address,
        out,
        &mut count,
        0,
    );
    let extra_count = count;
    append_caller_rvas_from_iter(
        slots.iter().copied(),
        module_base,
        exec_base,
        exec_end,
        fault_address,
        out,
        &mut count,
        extra_count,
    );
    count
}

/// Safely collects bounded in-module caller RVAs from a live faulting thread's stack using
/// zero heap allocation and zero unwinding.
///
/// Walks a validated frame-pointer chain first (when available); if frame pointers are omitted
/// or yield fewer than two in-module callers, falls back to a bounded word scan over
/// `[scan_lo, scan_hi)`. Every pointer dereference is strictly bounds- and alignment-checked
/// against `[scan_lo, scan_hi) ⊆ [readable_low, stack_base)`.
///
/// # Safety
/// Every byte in `[readable_low, stack_base)` must be mapped and readable for the duration of
/// this call when `readable_low != 0 && stack_base > readable_low`.
#[cfg(any(
    all(target_os = "windows", not(miri)),
    all(unix, not(target_os = "linux"), not(miri))
))]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn collect_caller_rvas_live(
    rsp: usize,
    fp: usize,
    lr: usize,
    readable_low: usize,
    stack_base: usize,
    allow_below_readable_low: bool,
    module_base: usize,
    exec_base: usize,
    exec_end: usize,
    fault_address: usize,
    out: &mut [u64],
) -> usize {
    let mut count = 0usize;
    if lr != 0 {
        push_caller_rva(
            lr,
            module_base,
            exec_base,
            exec_end,
            fault_address,
            out,
            &mut count,
            0,
        );
    }
    let Some((scan_lo, scan_hi)) =
        validated_stack_scan_range(rsp, readable_low, stack_base, allow_below_readable_low)
    else {
        return count;
    };

    let word = std::mem::size_of::<usize>();
    let align_mask = word - 1;
    let fp_start_count = count;

    // Step 1: Validated frame-pointer chain walk (strictly ascending, aligned, in-bounds).
    let mut cur_fp = fp;
    if cur_fp >= scan_lo
        && (cur_fp & align_mask) == 0
        && cur_fp
            .checked_add(2 * word)
            .is_some_and(|end| end <= scan_hi)
    {
        for _ in 0..MAX_FP_WALK_HOPS {
            if count >= out.len() {
                break;
            }
            // SAFETY: `cur_fp` is word-aligned and `[cur_fp, cur_fp + 2 * word) ⊆ [scan_lo, scan_hi)
            // ⊆ [readable_low, stack_base)`, which is mapped and readable per the caller contract.
            let (next_fp, ret_addr) = unsafe {
                let next_fp = std::ptr::read_volatile(cur_fp as *const usize);
                let ret_addr = std::ptr::read_volatile((cur_fp + word) as *const usize);
                (next_fp, ret_addr)
            };
            push_caller_rva(
                ret_addr,
                module_base,
                exec_base,
                exec_end,
                fault_address,
                out,
                &mut count,
                fp_start_count,
            );
            if next_fp <= cur_fp
                || (next_fp & align_mask) != 0
                || next_fp
                    .checked_add(2 * word)
                    .is_none_or(|end| end > scan_hi)
            {
                break;
            }
            cur_fp = next_fp;
        }
    }

    // Step 2: If frame pointers were omitted or stopped after < 2 frames, perform a bounded
    // conservative scan across `[scan_lo, scan_hi)` for addresses inside `[exec_base, exec_end)`.
    let fp_found = count - fp_start_count;
    if fp_found < 2 && count < out.len() {
        let prefix_len = count;
        let scan_words = (scan_hi - scan_lo) / word;
        append_caller_rvas_from_iter(
            (0..scan_words).map(|i| {
                let addr = scan_lo + i * word;
                // SAFETY: `addr` is word-aligned and `[addr, addr + word) ⊆ [scan_lo, scan_hi)
                // ⊆ [readable_low, stack_base)`.
                unsafe { std::ptr::read_volatile(addr as *const usize) }
            }),
            module_base,
            exec_base,
            exec_end,
            fault_address,
            out,
            &mut count,
            prefix_len,
        );
    }
    count
}

/// Optional zero-allocation thread and stack context captured inside a native crash handler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeCrashContext<'a> {
    /// OS thread name at crash time (omitted from JSON when empty).
    pub thread_name: &'a str,
    /// High address of the faulting thread's stack (omitted from JSON when `0`).
    pub stack_base: u64,
    /// Low address of the faulting thread's stack (omitted from JSON when `0`).
    pub stack_limit: u64,
    /// Faulting stack pointer (`rsp`/`sp`/`esp`; omitted from JSON when `0`).
    pub rsp: u64,
    /// Bounded slice of heuristic in-module return-address candidate RVAs scanned from the
    /// faulting thread's stack (filtered to executable code sections; not a full DWARF/SEH
    /// unwind backtrace; omitted from JSON when empty).
    pub caller_rvas: &'a [u64],
    /// The address the faulting instruction touched, when the OS reported one. The RVA already
    /// names the instruction, so this replaces the instruction address as `fault_address`.
    pub accessed_address: Option<u64>,
    /// When the fault happened (Unix ms); `0` falls back to the last milestone's time.
    pub crashed_at_ms: u64,
    /// The unwound stack, innermost first, as `module+0xOFFSET` (omitted from JSON when empty).
    pub stack_frames: &'a [FrameText],
}

/// One `module+0xOFFSET` frame, written without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameText {
    bytes: [u8; 64],
    len: usize,
}

impl FrameText {
    #[cfg(any(all(target_os = "windows", target_arch = "x86_64"), test))]
    pub(crate) const fn empty() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }

    /// A name too long for the slot is cut; the offset always fits.
    #[cfg(any(all(target_os = "windows", target_arch = "x86_64"), test))]
    pub(crate) fn set(&mut self, module: &str, offset: u64) {
        const OFFSET_ROOM: usize = 3 + 16;
        let mut end = module.len().min(self.bytes.len() - OFFSET_ROOM);
        while !module.is_char_boundary(end) {
            end -= 1;
        }
        let mut writer = FixedWriter::new(&mut self.bytes);
        writer.push_bytes(&module.as_bytes()[..end]);
        writer.push_bytes(b"+0x");
        let digits = (16 - offset.leading_zeros() as usize / 4).max(1);
        for shift in (0..digits).rev() {
            let digit = ((offset >> (shift * 4)) & 0xf) as usize;
            writer.push_bytes(&[b"0123456789abcdef"[digit]]);
        }
        self.len = writer.len;
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// Borrowed metadata snapshot written by the zero-allocation VEH formatter.
#[derive(Clone, Copy, Debug)]
pub struct VehMetadataSnapshot<'a> {
    pub plugin_id: &'a str,
    pub plugin_name: &'a str,
    pub plugin_version: &'a str,
    pub git_sha: &'a str,
    pub format: &'a str,
    pub host_name: &'a str,
    pub host_process: &'a str,
    pub pid: u32,
    pub process_start_id: u64,
    pub instance_id: u64,
    pub os: &'a str,
    pub os_version: &'a str,
    pub cpu_arch: &'a str,
    pub gpu_backend: &'a str,
    pub gpu_adapter: &'a str,
    pub gpu_driver_version: &'a str,
    pub last_milestone: &'a str,
    pub last_milestone_at_ms: u64,
    pub started_at_ms: u64,
    pub module_name: &'a str,
}

/// Fixed-capacity byte writer backed by a caller-supplied `&mut [u8]` slice.
/// Performs zero heap allocations and never panics on truncation.
struct FixedWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> FixedWriter<'a> {
    const fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.len);
        let n = bytes.len().min(avail);
        if n > 0 {
            self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
            self.len += n;
        }
    }

    fn push_u64(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut idx = digits.len();
        if value == 0 {
            self.push_bytes(b"0");
            return;
        }
        while value > 0 && idx > 0 {
            idx -= 1;
            digits[idx] = b'0' + (value % 10) as u8;
            value /= 10;
        }
        self.push_bytes(&digits[idx..]);
    }

    fn push_json_escaped(&mut self, text: &str) {
        for &b in text.as_bytes() {
            match b {
                b'"' => self.push_bytes(b"\\\""),
                b'\\' => self.push_bytes(b"\\\\"),
                b'\n' => self.push_bytes(b"\\n"),
                b'\r' => self.push_bytes(b"\\r"),
                b'\t' => self.push_bytes(b"\\t"),
                c if c < 0x20 => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let esc = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[usize::from(c >> 4)],
                        HEX[usize::from(c & 0x0f)],
                    ];
                    self.push_bytes(&esc);
                }
                c => self.push_bytes(&[c]),
            }
        }
    }

    fn kv_str(&mut self, first: &mut bool, key: &str, value: &str) {
        if !*first {
            self.push_bytes(b",");
        }
        *first = false;
        self.push_bytes(b"\"");
        self.push_json_escaped(key);
        self.push_bytes(b"\":\"");
        self.push_json_escaped(value);
        self.push_bytes(b"\"");
    }

    fn kv_u64(&mut self, first: &mut bool, key: &str, value: u64) {
        if !*first {
            self.push_bytes(b",");
        }
        *first = false;
        self.push_bytes(b"\"");
        self.push_json_escaped(key);
        self.push_bytes(b"\":");
        self.push_u64(value);
    }
}

/// Formats a complete [`super::DiagnosticsReport`] JSON document for a native VEH crash
/// directly into `buf` with zero heap allocations. Returns the number of bytes written.
#[must_use]
pub fn format_veh_json_into(
    buf: &mut [u8],
    meta: &VehMetadataSnapshot<'_>,
    code: u32,
    fault_address: u64,
    module_base: u64,
) -> usize {
    format_native_crash_json_into(
        buf,
        meta,
        code,
        exception_code_name(code),
        fault_address,
        module_base,
    )
}

/// Like [`format_veh_json_into`] with an explicit exception name (Unix signal names such as
/// `SIGSEGV`, whose numbers have no NTSTATUS meaning).
#[must_use]
pub fn format_native_crash_json_into(
    buf: &mut [u8],
    meta: &VehMetadataSnapshot<'_>,
    code: u32,
    exception_name: &str,
    fault_address: u64,
    module_base: u64,
) -> usize {
    format_native_crash_with_context_into(
        buf,
        meta,
        code,
        exception_name,
        fault_address,
        module_base,
        &NativeCrashContext::default(),
    )
}

/// Formats a complete [`super::DiagnosticsReport`] JSON document for a native crash with
/// optional thread name, stack bounds, `rsp`, and bounded in-module caller RVAs directly into
/// `buf` with zero heap allocations.
///
/// Empty or zero context fields are omitted so output stays backwards-compatible when stack
/// or thread capture is unavailable.
#[must_use]
pub fn format_native_crash_with_context_into(
    buf: &mut [u8],
    meta: &VehMetadataSnapshot<'_>,
    code: u32,
    exception_name: &str,
    fault_address: u64,
    module_base: u64,
    ctx: &NativeCrashContext<'_>,
) -> usize {
    let rva = compute_rva(fault_address, module_base).unwrap_or(0);
    let mut w = FixedWriter::new(buf);
    w.push_bytes(b"{");
    let mut first = true;
    w.kv_u64(&mut first, "schema_version", u64::from(SCHEMA_VERSION));
    w.kv_str(&mut first, "kind", ReportKind::NativeCrash.as_str());

    // Deterministic report_id: "native-crash-<pid>-<inst>"
    w.push_bytes(b",\"report_id\":\"native-crash-");
    w.push_u64(u64::from(meta.pid));
    w.push_bytes(b"-");
    w.push_u64(meta.instance_id);
    w.push_bytes(b"\"");

    w.kv_str(&mut first, "plugin_id", meta.plugin_id);
    w.kv_str(&mut first, "plugin_name", meta.plugin_name);
    w.kv_str(&mut first, "plugin_version", meta.plugin_version);
    w.kv_str(&mut first, "git_sha", meta.git_sha);
    w.kv_str(&mut first, "format", meta.format);
    w.kv_str(&mut first, "host_name", meta.host_name);
    w.kv_str(&mut first, "host_process", meta.host_process);
    w.kv_u64(&mut first, "pid", u64::from(meta.pid));
    if meta.process_start_id != 0 {
        w.kv_u64(&mut first, "process_start_id", meta.process_start_id);
    }
    w.kv_u64(&mut first, "instance_id", meta.instance_id);
    w.kv_str(&mut first, "os", meta.os);
    w.kv_str(&mut first, "os_version", meta.os_version);
    w.kv_str(&mut first, "cpu_arch", meta.cpu_arch);
    w.kv_str(&mut first, "gpu_backend", meta.gpu_backend);
    w.kv_str(&mut first, "gpu_adapter", meta.gpu_adapter);
    w.kv_str(&mut first, "gpu_driver_version", meta.gpu_driver_version);
    w.kv_u64(&mut first, "started_at_ms", meta.started_at_ms);
    let crashed_at_ms = ctx.crashed_at_ms.max(meta.last_milestone_at_ms);
    w.kv_u64(&mut first, "detected_at_ms", crashed_at_ms);
    w.kv_str(&mut first, "last_milestone", meta.last_milestone);
    w.kv_u64(
        &mut first,
        "last_milestone_at_ms",
        meta.last_milestone_at_ms,
    );
    w.kv_u64(
        &mut first,
        "elapsed_since_milestone_ms",
        crashed_at_ms - meta.last_milestone_at_ms,
    );
    if !ctx.stack_frames.is_empty() {
        w.push_bytes(b",\"hang_frames\":[");
        for (idx, frame) in ctx.stack_frames.iter().take(MAX_STACK_FRAMES).enumerate() {
            w.push_bytes(if idx > 0 { b",\"" } else { b"\"" });
            w.push_json_escaped(frame.as_str());
            w.push_bytes(b"\"");
        }
        w.push_bytes(b"]");
    }
    w.push_bytes(b",\"breadcrumbs\":[],\"native_crash\":{");
    let mut nf = true;
    w.kv_u64(&mut nf, "exception_code", u64::from(code));
    w.kv_str(&mut nf, "exception_name", exception_name);
    w.kv_u64(&mut nf, "rva", rva);
    w.kv_u64(&mut nf, "module_base", module_base);
    w.kv_u64(
        &mut nf,
        "fault_address",
        ctx.accessed_address.unwrap_or(fault_address),
    );
    w.kv_str(&mut nf, "module_name", meta.module_name);
    if !ctx.thread_name.is_empty() {
        w.kv_str(&mut nf, "thread_name", ctx.thread_name);
    }
    if ctx.stack_base != 0 {
        w.kv_u64(&mut nf, "stack_base", ctx.stack_base);
    }
    if ctx.stack_limit != 0 {
        w.kv_u64(&mut nf, "stack_limit", ctx.stack_limit);
    }
    if ctx.rsp != 0 {
        w.kv_u64(&mut nf, "rsp", ctx.rsp);
    }
    if !ctx.caller_rvas.is_empty() {
        w.push_bytes(b",\"caller_rvas\":[");
        let cap = ctx.caller_rvas.len().min(MAX_CALLER_RVAS);
        for (idx, &caller_rva) in ctx.caller_rvas[..cap].iter().enumerate() {
            if idx > 0 {
                w.push_bytes(b",");
            }
            w.push_u64(caller_rva);
        }
        w.push_bytes(b"]");
    }
    w.push_bytes(b"}}");
    w.len
}

// ---------------------------------------------------------------------------
// Windows-only scoped VEH installation & zero-allocation emergency writer
// ---------------------------------------------------------------------------

#[cfg(all(target_os = "windows", not(miri)))]
mod win_impl {
    use std::cell::UnsafeCell;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_WRITE, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FlushFileBuffers,
        WriteFile,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_RECORD;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, CONTEXT, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
        GetThreadContext, RemoveVectoredExceptionHandler,
    };
    #[cfg(target_arch = "x86_64")]
    use windows_sys::Win32::System::Diagnostics::Debug::{
        RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
    };
    use windows_sys::Win32::System::Kernel::NT_TIB;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        PAGE_WRITECOPY, VirtualQuery,
    };
    use windows_sys::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, GetCurrentThreadStackLimits, OpenThread,
        ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
        THREAD_SUSPEND_RESUME,
    };

    use super::{
        CANDIDATE_EXTENSION, CANDIDATE_THREAD, FrameText, MAX_CALLER_RVAS, MAX_STACK_FRAMES,
        MAX_THREAD_NAME_BYTES, NativeCrashContext, STATUS_ACCESS_VIOLATION, STATUS_IN_PAGE_ERROR,
        STATUS_STACK_OVERFLOW, VehMetadataSnapshot, access_fault_name, address_in_module_range,
        candidate_pending, collect_caller_rvas_live, encode_utf16_into_utf8,
        format_native_crash_with_context_into, is_fatal_exception_code, parse_pe_exec_range,
        parse_pe_size_of_image,
    };

    const PATH_UTF16_CAP: usize = 320;
    const OUT_BUF_CAP: usize = 8192;
    /// A fault this soon after a saved one belongs to the same crash, and must not replace it.
    const SAME_CRASH_MS: u64 = 3_000;
    /// `THREADINFOCLASS::ThreadNameInformation` (`winternl.h`).
    const THREAD_NAME_INFORMATION: u32 = 38;
    const THREAD_NAME_RAW_WORDS: usize = 64; // 512 bytes, 8-byte aligned
    /// UTF-16LE `"ntdll.dll\0"` for cold-thread `GetModuleHandleW`.
    const NTDLL_W: [u16; 10] = [
        0x006e, 0x0074, 0x0064, 0x006c, 0x006c, 0x002e, 0x0064, 0x006c, 0x006c, 0,
    ];

    type NtQueryInformationThreadFn =
        unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    /// Small fixed-size UTF-8 field stored inside the double-buffered VEH snapshot.
    #[derive(Clone, Copy)]
    struct FixedStr<const N: usize> {
        bytes: [u8; N],
        len: usize,
    }

    impl<const N: usize> FixedStr<N> {
        const fn empty() -> Self {
            Self {
                bytes: [0; N],
                len: 0,
            }
        }

        fn set(&mut self, text: &str) {
            let mut end = text.len().min(N);
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            self.bytes[..end].copy_from_slice(&text.as_bytes()[..end]);
            self.len = end;
        }

        fn as_str(&self) -> &str {
            std::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
        }
    }

    #[derive(Clone, Copy)]
    struct VehSlot {
        ready: bool,
        path_utf16: [u16; PATH_UTF16_CAP],
        plugin_id: FixedStr<64>,
        plugin_name: FixedStr<64>,
        plugin_version: FixedStr<32>,
        git_sha: FixedStr<48>,
        format: FixedStr<24>,
        host_name: FixedStr<64>,
        host_process: FixedStr<96>,
        pid: u32,
        process_start_id: u64,
        instance_id: u64,
        os_version: FixedStr<64>,
        gpu_backend: FixedStr<32>,
        gpu_adapter: FixedStr<96>,
        gpu_driver_version: FixedStr<64>,
        last_milestone: FixedStr<48>,
        last_milestone_at_ms: u64,
        started_at_ms: u64,
        module_name: FixedStr<96>,
    }

    impl VehSlot {
        const fn empty() -> Self {
            Self {
                ready: false,
                path_utf16: [0; PATH_UTF16_CAP],
                plugin_id: FixedStr::empty(),
                plugin_name: FixedStr::empty(),
                plugin_version: FixedStr::empty(),
                git_sha: FixedStr::empty(),
                format: FixedStr::empty(),
                host_name: FixedStr::empty(),
                host_process: FixedStr::empty(),
                pid: 0,
                process_start_id: 0,
                instance_id: 0,
                os_version: FixedStr::empty(),
                gpu_backend: FixedStr::empty(),
                gpu_adapter: FixedStr::empty(),
                gpu_driver_version: FixedStr::empty(),
                last_milestone: FixedStr::empty(),
                last_milestone_at_ms: 0,
                started_at_ms: 0,
                module_name: FixedStr::empty(),
            }
        }
    }

    struct SyncCell<T>(UnsafeCell<T>);
    // SAFETY: Access to `SLOTS` is serialized on the writer side by `SLOT_WRITER_LOCK`
    // (writing strictly to `1 - ACTIVE_SLOT` before publishing with `Release`), and
    // `VEH_OUT_BUF` is exclusively accessed by the single thread that wins `VEH_WRITING`.
    unsafe impl<T> Sync for SyncCell<T> {}

    static SLOTS: [SyncCell<VehSlot>; 2] = [
        SyncCell(UnsafeCell::new(VehSlot::empty())),
        SyncCell(UnsafeCell::new(VehSlot::empty())),
    ];
    static ACTIVE_SLOT: AtomicUsize = AtomicUsize::new(0);
    static SLOT_WRITER_LOCK: Mutex<()> = Mutex::new(());
    static VEH_OUT_BUF: SyncCell<[u8; OUT_BUF_CAP]> = SyncCell(UnsafeCell::new([0; OUT_BUF_CAP]));
    static VEH_THREAD_NAME_RAW: SyncCell<[u64; THREAD_NAME_RAW_WORDS]> =
        SyncCell(UnsafeCell::new([0; THREAD_NAME_RAW_WORDS]));
    static VEH_THREAD_NAME_UTF8: SyncCell<[u8; MAX_THREAD_NAME_BYTES]> =
        SyncCell(UnsafeCell::new([0; MAX_THREAD_NAME_BYTES]));
    static VEH_CALLER_RVAS: SyncCell<[u64; MAX_CALLER_RVAS]> =
        SyncCell(UnsafeCell::new([0; MAX_CALLER_RVAS]));
    static VEH_WRITING: AtomicBool = AtomicBool::new(false);
    /// `GetTickCount64` of the last saved fault in our own module; 0 for none.
    static LAST_OWN_FAULT: AtomicU64 = AtomicU64::new(0);
    static VEH_PATH: SyncCell<[u16; PATH_UTF16_CAP + CANDIDATE_EXTENSION.len() + 1]> = SyncCell(
        UnsafeCell::new([0; PATH_UTF16_CAP + CANDIDATE_EXTENSION.len() + 1]),
    );
    #[cfg(target_arch = "x86_64")]
    static VEH_UNWIND: SyncCell<std::mem::MaybeUninit<AlignedContext>> =
        SyncCell(UnsafeCell::new(std::mem::MaybeUninit::uninit()));
    #[cfg(target_arch = "x86_64")]
    static VEH_ADDRESSES: SyncCell<[usize; MAX_STACK_FRAMES]> =
        SyncCell(UnsafeCell::new([0; MAX_STACK_FRAMES]));
    #[cfg(target_arch = "x86_64")]
    static VEH_FRAMES: SyncCell<[FrameText; MAX_STACK_FRAMES]> =
        SyncCell(UnsafeCell::new([FrameText::empty(); MAX_STACK_FRAMES]));
    #[derive(Clone, Copy)]
    struct OwnModuleBounds {
        base: usize,
        end: usize,
        exec_base: usize,
        exec_end: usize,
        name: FixedStr<96>,
    }

    static OWN_MODULE_BOUNDS: std::sync::OnceLock<OwnModuleBounds> = std::sync::OnceLock::new();
    static OWN_MODULE: AtomicUsize = AtomicUsize::new(0);
    static OWN_MODULE_END: AtomicUsize = AtomicUsize::new(0);
    static OWN_EXEC_BASE: AtomicUsize = AtomicUsize::new(0);
    static OWN_EXEC_END: AtomicUsize = AtomicUsize::new(0);
    static NT_QUERY_INFO_THREAD: AtomicUsize = AtomicUsize::new(0);

    struct VehRegistration {
        refcount: usize,
        handle: usize,
    }

    static VEH_REG: Mutex<VehRegistration> = Mutex::new(VehRegistration {
        refcount: 0,
        handle: 0,
    });

    fn self_module_anchor() {}

    /// Cold-path only: queries our own PE image base, bounds, executable section range, and
    /// module filename once and caches them for lock-free / loader-lock-free reads by the VEH
    /// handler and watchdog stalled-thread frame capture.
    fn init_own_module_cache() -> Option<OwnModuleBounds> {
        if let Some(cached) = OWN_MODULE_BOUNDS.get() {
            return Some(*cached);
        }
        let (own_mod, own_name) = query_own_module();
        if own_mod == 0 {
            return None;
        }
        // SAFETY: `own_mod` is our own live loaded PE module base; reading its first 4096 bytes
        // (one mapped PE header page) on a cold lifecycle thread is always valid.
        let header_page = unsafe { std::slice::from_raw_parts(own_mod as *const u8, 4096) };
        let size_of_image = parse_pe_size_of_image(header_page)?;
        let own_end = own_mod.saturating_add(size_of_image);
        let (exec_base, exec_end) =
            parse_pe_exec_range(header_page).map_or((own_mod, own_end), |(lo, hi)| {
                let start = own_mod.saturating_add(lo).min(own_end);
                let end = own_mod.saturating_add(hi).min(own_end);
                if end > start {
                    (start, end)
                } else {
                    (own_mod, own_end)
                }
            });
        OWN_MODULE.store(own_mod, Ordering::Release);
        OWN_MODULE_END.store(own_end, Ordering::Release);
        OWN_EXEC_BASE.store(exec_base, Ordering::Release);
        OWN_EXEC_END.store(exec_end, Ordering::Release);
        let bounds = OwnModuleBounds {
            base: own_mod,
            end: own_end,
            exec_base,
            exec_end,
            name: own_name,
        };
        let _ = OWN_MODULE_BOUNDS.set(bounds);
        Some(*OWN_MODULE_BOUNDS.get().unwrap_or(&bounds))
    }

    fn query_own_module() -> (usize, FixedStr<96>) {
        let mut hmod: HMODULE = std::ptr::null_mut();
        let addr = (self_module_anchor as *const ()).cast::<u16>();
        // SAFETY: `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | UNCHANGED_REFCOUNT` resolves
        // the `HMODULE` containing `self_module_anchor` without altering its reference count.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                addr,
                &raw mut hmod,
            )
        };
        if ok == 0 || hmod.is_null() {
            return (0, FixedStr::empty());
        }
        let mut wide = [0u16; 260];
        #[expect(
            clippy::cast_possible_truncation,
            reason = "wide buffer length is 260, fits in u32"
        )]
        let wide_len = wide.len() as u32;
        // SAFETY: `hmod` is a valid module handle and `wide` has length `wide_len` (260).
        let len = unsafe { GetModuleFileNameW(hmod, wide.as_mut_ptr(), wide_len) };
        let mut name = FixedStr::empty();
        if len > 0 {
            let path = String::from_utf16_lossy(&wide[..(len as usize).min(wide.len())]);
            let base = path.rsplit(['\\', '/']).next().unwrap_or(&path);
            name.set(base);
        }
        (hmod as usize, name)
    }

    /// Reference-counted installation of our scoped VEH handler.
    pub(crate) fn acquire_veh() {
        let mut reg = VEH_REG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.refcount = reg.refcount.saturating_add(1);
        if reg.refcount != 1 {
            return;
        }
        if init_own_module_cache().is_none() {
            return;
        }

        // Resolve `ntdll!NtQueryInformationThread` once on a cold thread so the VEH callback
        // can query `ThreadNameInformation` into a static buffer with zero heap allocation and
        // zero loader lock (unlike `GetThreadDescription`, which calls `LocalAlloc`).
        // SAFETY: `NTDLL_W` and the C string are NUL-terminated; called on a cold thread.
        unsafe {
            let ntdll = GetModuleHandleW(NTDLL_W.as_ptr());
            if !ntdll.is_null()
                && let Some(proc) =
                    GetProcAddress(ntdll, c"NtQueryInformationThread".as_ptr().cast())
            {
                NT_QUERY_INFO_THREAD.store(proc as *const () as usize, Ordering::Release);
            }
        }
        // SAFETY: `veh_handler` has the exact `PVECTORED_EXCEPTION_HANDLER` ABI, performs
        // no Rust heap allocations, no loader-lock calls, and no mutex locking, and is removed
        // before DLL unload. Append (`0`) so debuggers/first-chance handlers see exceptions first.
        let handle = unsafe { AddVectoredExceptionHandler(0, Some(veh_handler)) };
        reg.handle = handle as usize;
    }

    /// Releases one session's claim on the VEH handler, removing it when the last session drops.
    pub(crate) fn release_veh() {
        let mut reg = VEH_REG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reg.refcount == 0 {
            return;
        }
        reg.refcount -= 1;
        if reg.refcount == 0 && reg.handle != 0 {
            let handle = reg.handle as *const c_void;
            reg.handle = 0;
            // SAFETY: `handle` was returned by `AddVectoredExceptionHandler` and is removed once.
            unsafe {
                let _ = RemoveVectoredExceptionHandler(handle);
            }
        }
    }

    /// Publishes an updated metadata snapshot + destination crash file path into the inactive
    /// VEH slot and flips `ACTIVE_SLOT` atomically (cold lifecycle threads only).
    pub(crate) fn publish_veh_snapshot(crash_file_path: &Path, meta: &VehMetadataSnapshot<'_>) {
        let _guard = SLOT_WRITER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if VEH_WRITING.load(Ordering::SeqCst) {
            // A crash handler is reading the published slot, which the publish after this one
            // would overwrite.
            return;
        }
        let cur = ACTIVE_SLOT.load(Ordering::SeqCst);
        let next = 1 - cur;
        let own_name = init_own_module_cache().map_or_else(FixedStr::empty, |m| m.name);

        let mut slot = VehSlot::empty();
        let mut w_len = 0usize;
        for unit in crash_file_path.as_os_str().encode_wide() {
            if w_len + 1 >= PATH_UTF16_CAP {
                w_len = 0;
                break;
            }
            slot.path_utf16[w_len] = unit;
            w_len += 1;
        }
        if w_len == 0 {
            return;
        }
        slot.path_utf16[w_len] = 0;
        slot.plugin_id.set(meta.plugin_id);
        slot.plugin_name.set(meta.plugin_name);
        slot.plugin_version.set(meta.plugin_version);
        slot.git_sha.set(meta.git_sha);
        slot.format.set(meta.format);
        slot.host_name.set(meta.host_name);
        slot.host_process.set(meta.host_process);
        slot.pid = meta.pid;
        slot.process_start_id = meta.process_start_id;
        slot.instance_id = meta.instance_id;
        slot.os_version.set(meta.os_version);
        slot.gpu_backend.set(meta.gpu_backend);
        slot.gpu_adapter.set(meta.gpu_adapter);
        slot.gpu_driver_version.set(meta.gpu_driver_version);
        slot.last_milestone.set(meta.last_milestone);
        slot.last_milestone_at_ms = meta.last_milestone_at_ms;
        slot.started_at_ms = meta.started_at_ms;
        if meta.module_name.is_empty() {
            slot.module_name = own_name;
        } else {
            slot.module_name.set(meta.module_name);
        }
        slot.ready = true;

        // SAFETY: `SLOT_WRITER_LOCK` serializes writers and `next` is not the currently
        // published `ACTIVE_SLOT`.
        unsafe {
            *SLOTS[next].0.get() = slot;
        }
        ACTIVE_SLOT.store(next, Ordering::SeqCst);
    }

    /// Returns the current thread's `NT_TIB` pointer from the TEB register without syscalls.
    #[cfg(target_arch = "x86_64")]
    fn current_tib() -> *const NT_TIB {
        const _: () = assert!(std::mem::offset_of!(NT_TIB, Self_) == 0x30);
        let tib: *const NT_TIB;
        // SAFETY: On Windows x86_64 user-mode, `gs:[0x30]` is `NT_TIB::Self_` (matches
        // `NtCurrentTeb()` in `winnt.h`).
        unsafe {
            std::arch::asm!(
                "mov {}, gs:[0x30]",
                out(reg) tib,
                options(nostack, pure, readonly),
            );
        }
        tib
    }

    #[cfg(target_arch = "aarch64")]
    fn current_tib() -> *const NT_TIB {
        let tib: *const NT_TIB;
        // SAFETY: On Windows ARM64, register `x18` holds the current thread's TEB/NT_TIB.
        unsafe {
            std::arch::asm!(
                "mov {}, x18",
                out(reg) tib,
                options(nostack, pure, readonly),
            );
        }
        tib
    }

    #[cfg(target_arch = "x86")]
    fn current_tib() -> *const NT_TIB {
        const _: () = assert!(std::mem::offset_of!(NT_TIB, Self_) == 0x18);
        let tib: *const NT_TIB;
        // SAFETY: On Windows x86 user-mode, `fs:[0x18]` is `NT_TIB::Self_`.
        unsafe {
            std::arch::asm!(
                "mov {}, fs:[0x18]",
                out(reg) tib,
                options(nostack, pure, readonly),
            );
        }
        tib
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")))]
    fn current_tib() -> *const NT_TIB {
        std::ptr::null()
    }

    /// Reads `(stack_base, stack_limit, committed_low)` lock-free from the TEB and
    /// `GetCurrentThreadStackLimits` (zero allocations, zero syscalls).
    fn capture_stack_bounds() -> (usize, usize, usize) {
        let mut reserved_low = 0usize;
        let mut high = 0usize;
        // SAFETY: `GetCurrentThreadStackLimits` reads two TEB fields into caller-owned slots.
        unsafe {
            GetCurrentThreadStackLimits(&raw mut reserved_low, &raw mut high);
        }
        let tib = current_tib();
        let (tib_base, tib_committed_low) = if tib.is_null() {
            (0, 0)
        } else {
            // SAFETY: `tib` is the current thread's live `NT_TIB`.
            unsafe { ((*tib).StackBase as usize, (*tib).StackLimit as usize) }
        };
        let stack_base = if high != 0 { high } else { tib_base };
        let stack_limit = if reserved_low != 0 {
            reserved_low
        } else {
            tib_committed_low
        };
        let committed_low = if tib_committed_low != 0 {
            tib_committed_low.max(reserved_low)
        } else {
            0
        };
        (stack_base, stack_limit, committed_low)
    }

    /// Extracts `(rsp, fp, lr)` from the OS-provided exception `CONTEXT`.
    ///
    /// # Safety
    /// `ctx` must be null or a valid pointer to the faulting thread's `CONTEXT`.
    unsafe fn extract_context_regs(ctx: *const CONTEXT) -> (usize, usize, usize) {
        if ctx.is_null() {
            return (0, 0, 0);
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "arm64ec"))]
        {
            // SAFETY: caller guarantees `ctx` is a valid x86_64 `CONTEXT`.
            unsafe {
                (
                    usize::try_from((*ctx).Rsp).unwrap_or(0),
                    usize::try_from((*ctx).Rbp).unwrap_or(0),
                    0,
                )
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: caller guarantees `ctx` is a valid aarch64 `CONTEXT`.
            unsafe {
                (
                    usize::try_from((*ctx).Sp).unwrap_or(0),
                    usize::try_from((*ctx).Anonymous.X[29]).unwrap_or(0),
                    usize::try_from((*ctx).Anonymous.X[30]).unwrap_or(0),
                )
            }
        }
        #[cfg(target_arch = "x86")]
        {
            // SAFETY: caller guarantees `ctx` is a valid x86 `CONTEXT`.
            unsafe { ((*ctx).Esp as usize, (*ctx).Ebp as usize, 0) }
        }
    }

    /// Queries the current thread's OS name into `VEH_THREAD_NAME_UTF8` with zero heap
    /// allocation via `ntdll!NtQueryInformationThread(ThreadNameInformation)`.
    ///
    /// # Safety
    /// Caller must hold exclusive access via `VEH_WRITING`.
    unsafe fn capture_thread_name<'a>() -> &'a str {
        let fn_addr = NT_QUERY_INFO_THREAD.load(Ordering::Acquire);
        if fn_addr == 0 {
            return "";
        }
        // SAFETY: `fn_addr` was resolved from `ntdll!NtQueryInformationThread` in `acquire_veh`.
        let query: NtQueryInformationThreadFn = unsafe { std::mem::transmute(fn_addr) };
        // SAFETY: caller holds exclusive access via `VEH_WRITING`.
        let raw_buf = unsafe { &mut *VEH_THREAD_NAME_RAW.0.get() };
        let raw_ptr = raw_buf.as_mut_ptr().cast::<c_void>();
        let raw_bytes = std::mem::size_of_val(raw_buf);
        let mut ret_len = 0u32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "raw_bytes is 512, fits in u32"
        )]
        // SAFETY: `query` is `ntdll!NtQueryInformationThread` resolved in `acquire_veh`,
        // `raw_ptr` points to 512 bytes of writable aligned static storage, and
        // `GetCurrentThread()` returns a valid pseudo-handle.
        let status = unsafe {
            query(
                GetCurrentThread(),
                THREAD_NAME_INFORMATION,
                raw_ptr,
                raw_bytes as u32,
                &raw mut ret_len,
            )
        };
        if status < 0 {
            return "";
        }
        // SAFETY: `raw_buf` is 8-byte aligned and 512 bytes >= `size_of::<UnicodeString>()`.
        let us = unsafe { std::ptr::read(raw_ptr.cast::<UnicodeString>()) };
        let str_bytes = usize::from(us.length);
        if str_bytes == 0 || (str_bytes & 1) != 0 || us.buffer.is_null() {
            return "";
        }
        let buf_start = raw_ptr as usize;
        let buf_end = buf_start + raw_bytes;
        let str_start = us.buffer as usize;
        if str_start < buf_start
            || (str_start & 1) != 0
            || str_start.checked_add(str_bytes).is_none_or(|e| e > buf_end)
        {
            return "";
        }
        // SAFETY: `us.buffer` is 2-byte aligned and strictly contained within `raw_buf`.
        let units = unsafe { std::slice::from_raw_parts(us.buffer, str_bytes / 2) };
        // SAFETY: caller holds exclusive access via `VEH_WRITING`.
        let utf8_buf = unsafe { &mut *VEH_THREAD_NAME_UTF8.0.get() };
        let utf8_len = encode_utf16_into_utf8(units, utf8_buf);
        std::str::from_utf8(&utf8_buf[..utf8_len]).unwrap_or("")
    }

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        if info.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: `info` is non-null and points to the OS-provided `EXCEPTION_POINTERS`.
        let (rec, ctx_ptr) = unsafe { ((*info).ExceptionRecord, (*info).ContextRecord) };
        if rec.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: `rec` is non-null and points to the OS-provided `EXCEPTION_RECORD`.
        let (code, fault_addr) = unsafe {
            (
                (*rec).ExceptionCode.cast_unsigned(),
                (*rec).ExceptionAddress,
            )
        };
        // A call through a null pointer faults at address 0.
        if !is_fatal_exception_code(code) || !super::reports_allowed() {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        let own_mod = OWN_MODULE.load(Ordering::Acquire);
        let own_end = OWN_MODULE_END.load(Ordering::Acquire);
        let in_own_code = address_in_module_range(fault_addr as usize, own_mod, own_end);
        // SAFETY: reads a counter.
        let now_ticks = unsafe { GetTickCount64() }.max(1);
        let last = LAST_OWN_FAULT.load(Ordering::Acquire);
        let same_crash = last != 0 && now_ticks.saturating_sub(last) < SAME_CRASH_MS;
        let foreign_ignored = !in_own_code && (candidate_pending() || !super::in_plugin_call());
        if own_mod == 0 || same_crash || foreign_ignored {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        if VEH_WRITING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: `VEH_WRITING` is held, and the pointers were checked above.
        let saved = unsafe {
            save_fault(
                rec,
                ctx_ptr.cast_const(),
                code,
                fault_addr as usize,
                in_own_code,
            )
        };
        if saved {
            if in_own_code {
                LAST_OWN_FAULT.store(now_ticks, Ordering::Release);
            } else {
                CANDIDATE_THREAD.store(super::current_thread(), Ordering::Release);
            }
        }
        // Open again: whoever called us may handle this fault, and a later one may be fatal.
        VEH_WRITING.store(false, Ordering::SeqCst);
        EXCEPTION_CONTINUE_SEARCH
    }

    /// Writes one fault's report. A fault in foreign code is saved only when our code is on the
    /// unwound stack, and as a candidate.
    ///
    /// # Safety
    /// The caller holds `VEH_WRITING`; `rec` is the live exception record; `ctx_ptr` is null or
    /// the faulting thread's context, and this is that thread.
    #[allow(clippy::too_many_lines)]
    unsafe fn save_fault(
        rec: *const EXCEPTION_RECORD,
        ctx_ptr: *const CONTEXT,
        code: u32,
        fault_addr: usize,
        in_own_code: bool,
    ) -> bool {
        let own_mod = OWN_MODULE.load(Ordering::Acquire);
        let own_end = OWN_MODULE_END.load(Ordering::Acquire);
        let idx = ACTIVE_SLOT.load(Ordering::SeqCst);
        // SAFETY: `idx` is always 0 or 1; reading the published snapshot without locking.
        let slot = unsafe { &*SLOTS[idx].0.get() };
        if slot.ready && slot.path_utf16[0] != 0 {
            let meta = VehMetadataSnapshot {
                plugin_id: slot.plugin_id.as_str(),
                plugin_name: slot.plugin_name.as_str(),
                plugin_version: slot.plugin_version.as_str(),
                git_sha: slot.git_sha.as_str(),
                format: slot.format.as_str(),
                host_name: slot.host_name.as_str(),
                host_process: slot.host_process.as_str(),
                pid: slot.pid,
                process_start_id: slot.process_start_id,
                instance_id: slot.instance_id,
                os: std::env::consts::OS,
                os_version: slot.os_version.as_str(),
                cpu_arch: std::env::consts::ARCH,
                gpu_backend: slot.gpu_backend.as_str(),
                gpu_adapter: slot.gpu_adapter.as_str(),
                gpu_driver_version: slot.gpu_driver_version.as_str(),
                last_milestone: slot.last_milestone.as_str(),
                last_milestone_at_ms: slot.last_milestone_at_ms,
                started_at_ms: slot.started_at_ms,
                module_name: slot.module_name.as_str(),
            };

            // SAFETY: `ctx_ptr` comes from the OS-provided `EXCEPTION_POINTERS`.
            let (rsp, fp, lr) = unsafe { extract_context_regs(ctx_ptr) };
            let (stack_base, stack_limit, committed_low) = capture_stack_bounds();
            let readable_low = if committed_low != 0 {
                committed_low
            } else if rsp >= stack_limit && rsp < stack_base {
                rsp
            } else {
                0
            };
            let exec_base = OWN_EXEC_BASE.load(Ordering::Acquire);
            let exec_end = OWN_EXEC_END.load(Ordering::Acquire);
            let (scan_exec_base, scan_exec_end) = if exec_base != 0 && exec_end > exec_base {
                (exec_base, exec_end)
            } else {
                (own_mod, own_end)
            };

            // SAFETY: `VEH_WRITING` CAS succeeded, granting this thread exclusive access to
            // the static thread-name scratch buffers.
            let thread_name = unsafe { capture_thread_name() };
            // SAFETY: `VEH_WRITING` CAS succeeded, granting this thread exclusive access to
            // `VEH_CALLER_RVAS`.
            let caller_rvas_buf = unsafe { &mut *VEH_CALLER_RVAS.0.get() };
            // SAFETY: `[readable_low, stack_base)` is the current thread's committed stack
            // region obtained from `NT_TIB::StackLimit` / `StackBase`.
            let caller_count = unsafe {
                collect_caller_rvas_live(
                    rsp,
                    fp,
                    lr,
                    readable_low,
                    stack_base,
                    code == STATUS_STACK_OVERFLOW,
                    own_mod,
                    scan_exec_base,
                    scan_exec_end,
                    fault_addr,
                    caller_rvas_buf,
                )
            };
            // Unwinding costs more than the scan, and most foreign faults have nothing to do with
            // us, so it runs only when the scan saw us at all.
            if !in_own_code && caller_count == 0 {
                return false;
            }
            #[cfg(target_arch = "x86_64")]
            let (own_frame, stack_frames) = if code == STATUS_STACK_OVERFLOW {
                (None, &[][..])
            } else {
                // SAFETY: as this function's contract; the bounds are this thread's stack.
                unsafe { unwind_stack(ctx_ptr, readable_low, stack_base, own_mod, own_end) }
            };
            #[cfg(not(target_arch = "x86_64"))]
            let (own_frame, stack_frames): (Option<usize>, &[FrameText]) = (None, &[]);
            // Without unwinding, the innermost of our return addresses on the stack has to do.
            let own_frame = own_frame.or_else(|| {
                let unwound = cfg!(target_arch = "x86_64") && code != STATUS_STACK_OVERFLOW;
                (!unwound && caller_count > 0)
                    .then(|| own_mod + usize::try_from(caller_rvas_buf[0]).unwrap_or(0))
            });
            let fault_pc = if in_own_code {
                fault_addr
            } else if let Some(own_frame) = own_frame {
                own_frame
            } else {
                return false;
            };
            // SAFETY: `rec` is the OS-provided `EXCEPTION_RECORD` checked above.
            let accessed = unsafe {
                (matches!(code, STATUS_ACCESS_VIOLATION | STATUS_IN_PAGE_ERROR)
                    && (*rec).NumberParameters >= 2)
                    .then(|| {
                        (
                            (*rec).ExceptionInformation[0],
                            (*rec).ExceptionInformation[1],
                        )
                    })
            };
            let crash_ctx = NativeCrashContext {
                thread_name,
                stack_base: stack_base as u64,
                stack_limit: stack_limit as u64,
                rsp: rsp as u64,
                caller_rvas: &caller_rvas_buf[..caller_count],
                accessed_address: accessed.map(|(_, address)| address as u64),
                crashed_at_ms: now_unix_ms(),
                stack_frames,
            };

            // SAFETY: `VEH_WRITING` CAS succeeded, granting exclusive access to `VEH_OUT_BUF`.
            let out_buf = unsafe { &mut *VEH_OUT_BUF.0.get() };
            let written_len = format_native_crash_with_context_into(
                out_buf,
                &meta,
                code,
                access_fault_name(code, accessed.map(|(kind, _)| kind)),
                fault_pc as u64,
                own_mod as u64,
                &crash_ctx,
            );
            // SAFETY: `VEH_WRITING` grants exclusive access to `VEH_PATH`.
            let path = unsafe { &mut *VEH_PATH.0.get() };
            path[..PATH_UTF16_CAP].copy_from_slice(&slot.path_utf16);
            if !in_own_code {
                let end = path.iter().position(|&unit| unit == 0).unwrap_or(0);
                path[end] = u16::from(b'.');
                for (unit, byte) in path[end + 1..].iter_mut().zip(CANDIDATE_EXTENSION.bytes()) {
                    *unit = u16::from(byte);
                }
                path[end + 1 + CANDIDATE_EXTENSION.len()] = 0;
            }
            if written_len > 0 {
                // SAFETY: `slot.path_utf16` is NUL-terminated; `CreateFileW`/`WriteFile`/
                // `FlushFileBuffers`/`CloseHandle` are low-level kernel32 calls with no Rust allocs.
                unsafe {
                    let handle = CreateFileW(
                        path.as_ptr(),
                        GENERIC_WRITE,
                        FILE_SHARE_READ,
                        std::ptr::null(),
                        CREATE_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL,
                        std::ptr::null_mut(),
                    );
                    if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
                        let mut bytes_written: u32 = 0;
                        #[expect(
                            clippy::cast_possible_truncation,
                            reason = "written_len <= OUT_BUF_CAP, fits in u32"
                        )]
                        let wrote = WriteFile(
                            handle,
                            out_buf.as_ptr(),
                            written_len as u32,
                            &raw mut bytes_written,
                            std::ptr::null_mut(),
                        );
                        let _ = FlushFileBuffers(handle);
                        let _ = CloseHandle(handle);
                        return wrote != 0 && bytes_written as usize == written_len;
                    }
                }
            }
        }
        false
    }

    /// Unix milliseconds, from a clock read that takes no lock.
    fn now_unix_ms() -> u64 {
        const UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
        let mut time = windows_sys::Win32::Foundation::FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: fills the given value.
        unsafe { GetSystemTimeAsFileTime(&raw mut time) };
        let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        ticks.saturating_sub(UNIX_EPOCH_100NS) / 10_000
    }

    /// Unwinds the faulting thread with the module unwind tables, exactly as Windows does right
    /// after this handler to find an exception handler, so it takes no lock that Windows would
    /// not take next. Returns the innermost address in our module, and every frame by name.
    ///
    /// # Safety
    /// The caller holds `VEH_WRITING`; `start` is null or the calling thread's context at the
    /// fault; `[stack_low, stack_base)` is that thread's committed stack.
    #[cfg(target_arch = "x86_64")]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "addresses are 64-bit on this target"
    )]
    unsafe fn unwind_stack(
        start: *const CONTEXT,
        stack_low: usize,
        stack_base: usize,
        own_mod: usize,
        own_end: usize,
    ) -> (Option<usize>, &'static [FrameText]) {
        if start.is_null() || stack_low == 0 {
            return (None, &[]);
        }
        // SAFETY: `VEH_WRITING` grants exclusive access to the scratch statics.
        let (context, addresses, frames) = unsafe {
            let slot = (*VEH_UNWIND.0.get()).as_mut_ptr().cast::<CONTEXT>();
            std::ptr::copy_nonoverlapping(start, slot, 1);
            (
                &mut *slot,
                &mut *VEH_ADDRESSES.0.get(),
                &mut *VEH_FRAMES.0.get(),
            )
        };
        let mut count = 0;
        while count < addresses.len() {
            let pc = context.Rip;
            // A call through a null pointer faults at 0, and its caller is the next frame.
            if pc == 0 && count > 0 {
                break;
            }
            addresses[count] = pc as usize;
            count += 1;
            let sp = context.Rsp as usize;
            if sp < stack_low || sp % 8 != 0 || sp.saturating_add(8) > stack_base {
                break;
            }
            let mut base = 0_u64;
            // SAFETY: looks an address up in the unwind tables.
            let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut base, std::ptr::null_mut()) };
            if entry.is_null() {
                // A leaf function has no entry: its return address is on top of the stack.
                // SAFETY: `sp` is aligned and inside the committed stack.
                context.Rip = unsafe { *(sp as *const u64) };
                context.Rsp += 8;
            } else {
                let mut handler_data = std::ptr::null_mut();
                let mut frame = 0_u64;
                // SAFETY: `entry` describes the function at `pc`, and `context` is the frame.
                unsafe {
                    let _ = RtlVirtualUnwind(
                        UNW_FLAG_NHANDLER,
                        base,
                        pc,
                        entry,
                        context,
                        &raw mut handler_data,
                        &raw mut frame,
                        std::ptr::null_mut(),
                    );
                }
            }
            if context.Rsp as usize <= sp {
                break;
            }
        }
        for (frame, &address) in frames.iter_mut().zip(&addresses[..count]) {
            name_frame(frame, address);
        }
        let own = addresses[..count]
            .iter()
            .copied()
            .find(|&address| address_in_module_range(address, own_mod, own_end));
        (own, &frames[..count])
    }

    /// Names a frame from the kernel's memory map, without allocating or asking the loader.
    #[cfg(target_arch = "x86_64")]
    fn name_frame(frame: &mut FrameText, address: usize) {
        let mut path = [0_u16; 300];
        let (len, base) = super::super::stack::mapped_file(address, &mut path).unwrap_or((0, 0));
        let path = &path[..len];
        let name_start = path
            .iter()
            .rposition(|&unit| unit == u16::from(b'\\'))
            .map_or(0, |slash| slash + 1);
        let mut name = [0_u8; 64];
        let name_len = encode_utf16_into_utf8(&path[name_start..], &mut name);
        match std::str::from_utf8(&name[..name_len]) {
            Ok(name) if !name.is_empty() => frame.set(name, (address - base) as u64),
            _ => frame.set("unmapped", address as u64),
        }
    }

    /// RAII wrapper around a Win32 thread `HANDLE` obtained via `OpenThread`.
    /// Closes the handle automatically on drop so handles can never leak.
    pub(crate) struct OwnedThreadHandle(isize);

    impl OwnedThreadHandle {
        /// Opens a handle to the calling thread with `SUSPEND_RESUME | GET_CONTEXT |
        /// QUERY_INFORMATION`, returning `(tid, Some(handle))` on success.
        pub(crate) fn open_current() -> (u32, Option<Self>) {
            // SAFETY: `GetCurrentThreadId` has no preconditions.
            let tid = unsafe { GetCurrentThreadId() };
            if tid == 0 {
                return (0, None);
            }
            // SAFETY: `OpenThread` returns null on failure and a fresh handle we own on success.
            let handle = unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                    0,
                    tid,
                )
            };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                (tid, None)
            } else {
                (tid, Some(Self(handle as isize)))
            }
        }

        pub(crate) fn current_tid() -> u32 {
            // SAFETY: `GetCurrentThreadId` reads the current thread's TEB without side effects.
            unsafe { GetCurrentThreadId() }
        }

        fn raw(&self) -> HANDLE {
            self.0 as HANDLE
        }
    }

    impl Drop for OwnedThreadHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` is an owned handle returned by `OpenThread`, closed once here.
                unsafe {
                    let _ = CloseHandle(self.0 as HANDLE);
                }
                self.0 = 0;
            }
        }
    }

    #[repr(C, align(16))]
    struct AlignedContext(CONTEXT);

    struct ResumeGuard(HANDLE);
    impl Drop for ResumeGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was successfully suspended by `SuspendThread` in our caller.
            unsafe {
                let _ = ResumeThread(self.0);
            }
        }
    }

    unsafe fn extract_context_pc(ctx: *const CONTEXT) -> usize {
        if ctx.is_null() {
            return 0;
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "arm64ec"))]
        {
            // SAFETY: caller guarantees `ctx` is a valid x86_64 `CONTEXT`.
            unsafe { usize::try_from((*ctx).Rip).unwrap_or(0) }
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: caller guarantees `ctx` is a valid aarch64 `CONTEXT`.
            unsafe { usize::try_from((*ctx).Pc).unwrap_or(0) }
        }
        #[cfg(target_arch = "x86")]
        {
            // SAFETY: caller guarantees `ctx` is a valid x86 `CONTEXT`.
            unsafe { (*ctx).Eip as usize }
        }
    }

    /// Captures bounded `module+0xRVA` stack frames from a stalled non-audio Windows thread.
    ///
    /// Safety contract:
    /// - Performs ZERO Windows loader-lock calls (`GetModuleHandleExW` / `GetModuleFileNameW`)
    ///   anywhere on the hang path — uses only the `OnceLock`-cached own-module bounds populated
    ///   at cold `acquire_veh` time, so a stalled thread holding the OS loader lock can never
    ///   deadlock the watchdog before it writes the hang report.
    /// - Performs ZERO heap allocations and ZERO mutex locks between `SuspendThread` and
    ///   `ResumeThread`.
    /// - Always resumes the thread via `ResumeGuard` before formatting any `String` frames.
    /// - Never called on audio probes; skips gracefully if `SuspendThread`/`GetThreadContext` fails.
    pub(crate) fn capture_stalled_thread_frames(handle: &OwnedThreadHandle) -> Vec<String> {
        let Some(own) = OWN_MODULE_BOUNDS.get().copied() else {
            return Vec::new();
        };
        let own_mod = own.base;
        let own_end = own.end;
        let scan_exec_base = own.exec_base;
        let scan_exec_end = own.exec_end;

        // Pre-allocate all stack scratch buffers BEFORE suspending the target thread.
        // SAFETY: `CONTEXT` is a plain Win32 POD struct; zero-initializing before setting
        // `ContextFlags` is the documented Win32 pattern.
        let mut ctx: AlignedContext = unsafe { std::mem::zeroed() };
        #[cfg(any(target_arch = "x86_64", target_arch = "arm64ec"))]
        {
            // CONTEXT_AMD64 (0x0010_0000) | CONTEXT_CONTROL (0x1) | CONTEXT_INTEGER (0x2).
            ctx.0.ContextFlags = 0x0010_0003;
        }
        #[cfg(target_arch = "aarch64")]
        {
            // CONTEXT_ARM64 (0x0040_0000) | CONTEXT_CONTROL (0x1) | CONTEXT_INTEGER (0x2).
            ctx.0.ContextFlags = 0x0040_0003;
        }
        #[cfg(target_arch = "x86")]
        {
            // CONTEXT_i386 (0x0001_0000) | CONTEXT_CONTROL (0x1) | CONTEXT_INTEGER (0x2).
            ctx.0.ContextFlags = 0x0001_0003;
        }
        let mut raw_rvas = [0u64; MAX_CALLER_RVAS];
        let mut rva_count = 0usize;
        let mut captured_pc = 0usize;

        {
            let raw_handle = handle.raw();
            // SAFETY: `raw_handle` is a valid non-audio thread handle with `THREAD_SUSPEND_RESUME`.
            let prev_suspend = unsafe { SuspendThread(raw_handle) };
            if prev_suspend == u32::MAX {
                return Vec::new();
            }
            // RAII guard guarantees `ResumeThread` runs immediately when this block exits,
            // strictly before any allocation or formatting below.
            let _resume = ResumeGuard(raw_handle);

            // SAFETY: thread is suspended and `ctx.0` is 16-byte aligned with `ContextFlags` set.
            if unsafe { GetThreadContext(raw_handle, &raw mut ctx.0) } != 0 {
                // SAFETY: `GetThreadContext` populated `ctx.0`.
                let pc = unsafe { extract_context_pc(&raw const ctx.0) };
                // SAFETY: `GetThreadContext` populated `ctx.0`.
                let (rsp, fp, lr) = unsafe { extract_context_regs(&raw const ctx.0) };
                captured_pc = pc;

                if rsp != 0 {
                    // SAFETY: `MEMORY_BASIC_INFORMATION` is plain POD.
                    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                    // SAFETY: `VirtualQuery` is a pure kernel memory-map query with a valid
                    // output pointer `mbi`; it does not touch the process heap or loader lock.
                    let queried = unsafe {
                        VirtualQuery(
                            rsp as *const c_void,
                            &raw mut mbi,
                            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                        )
                    };
                    let readable_prot = PAGE_READONLY
                        | PAGE_READWRITE
                        | PAGE_WRITECOPY
                        | PAGE_EXECUTE_READ
                        | PAGE_EXECUTE_READWRITE
                        | PAGE_EXECUTE_WRITECOPY;
                    let is_readable = queried != 0
                        && mbi.State == MEM_COMMIT
                        && (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0
                        && (mbi.Protect & readable_prot) != 0;
                    if is_readable {
                        let region_lo = mbi.BaseAddress as usize;
                        let region_hi = region_lo.saturating_add(mbi.RegionSize);
                        // SAFETY: `[region_lo, region_hi)` is a committed, readable, non-guard
                        // region containing the suspended thread's live stack pointer `rsp`.
                        rva_count = unsafe {
                            collect_caller_rvas_live(
                                rsp,
                                fp,
                                lr,
                                region_lo,
                                region_hi,
                                false,
                                own_mod,
                                scan_exec_base,
                                scan_exec_end,
                                pc,
                                &mut raw_rvas,
                            )
                        };
                    }
                }
            }
            // `_resume` drops here -> `ResumeThread(raw_handle)` executes IMMEDIATELY.
        }

        // Target thread is now resumed. Format strictly against cached own-module bounds
        // without touching any Windows module-loader APIs (loader-lock safe).
        super::format_stalled_thread_frames(
            captured_pc,
            &raw_rvas[..rva_count],
            own_mod,
            own_end,
            own.name.as_str(),
        )
    }
}

/// Formats captured stalled-thread PC and caller RVAs. Own frames use the cached module bounds;
/// a PC in another module is named through [`super::stack::describe_address`], which on Windows
/// asks the kernel's memory map and never takes the loader lock.
#[cfg(any(test, all(target_os = "windows", not(miri))))]
pub(crate) fn format_stalled_thread_frames(
    captured_pc: usize,
    raw_rvas: &[u64],
    own_mod: usize,
    own_end: usize,
    own_name: &str,
) -> Vec<String> {
    let own_label = if own_name.is_empty() {
        "plugin"
    } else {
        own_name
    };
    let mut frames = Vec::with_capacity(raw_rvas.len().saturating_add(1).min(MAX_CALLER_RVAS));
    if captured_pc != 0 {
        if address_in_module_range(captured_pc, own_mod, own_end) {
            let pc_rva = (captured_pc - own_mod) as u64;
            frames.push(format!("{own_label}+0x{pc_rva:x}"));
        } else {
            frames.push(super::stack::describe_address(captured_pc));
        }
    }
    for &rva in raw_rvas {
        if frames.len() >= MAX_CALLER_RVAS {
            break;
        }
        let entry = format!("{own_label}+0x{rva:x}");
        if !frames.iter().any(|existing| existing == &entry) {
            frames.push(entry);
        }
    }
    frames
}

#[cfg(all(target_os = "windows", not(miri)))]
pub(crate) use win_impl::{
    OwnedThreadHandle, acquire_veh, capture_stalled_thread_frames, publish_veh_snapshot,
    release_veh,
};

#[cfg(all(unix, not(miri)))]
mod unix_impl;

#[cfg(all(unix, not(miri)))]
pub(crate) use unix_impl::{acquire_veh, publish_veh_snapshot, release_veh};

#[cfg(not(any(all(target_os = "windows", not(miri)), all(unix, not(miri)))))]
pub(crate) fn acquire_veh() {}

#[cfg(not(any(all(target_os = "windows", not(miri)), all(unix, not(miri)))))]
pub(crate) fn release_veh() {}

#[cfg(not(any(all(target_os = "windows", not(miri)), all(unix, not(miri)))))]
pub(crate) fn publish_veh_snapshot(
    _crash_file_path: &std::path::Path,
    _meta: &VehMetadataSnapshot<'_>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{DiagnosticsReport, transport};

    fn sample_meta() -> VehMetadataSnapshot<'static> {
        VehMetadataSnapshot {
            plugin_id: "com.example.crash",
            plugin_name: "DemoPlugin",
            plugin_version: "1.0.0",
            git_sha: "0123456789abcdef",
            format: "CLAP",
            host_name: "TestHost",
            host_process: "testhost",
            pid: 9001,
            process_start_id: 12345,
            instance_id: 4,
            os: "windows",
            os_version: "Windows 10.0.26100",
            cpu_arch: "x86_64",
            gpu_backend: "D3D11",
            gpu_adapter: "Test GPU",
            gpu_driver_version: "1.0",
            last_milestone: "audio_process_enter",
            last_milestone_at_ms: 1_700_000_000_500,
            started_at_ms: 1_700_000_000_000,
            module_name: "demo.clap",
        }
    }

    #[test]
    fn validated_stack_scan_range_enforces_bounds_alignment_and_overflow_clamping() {
        let word = std::mem::size_of::<usize>();
        let low = 0x10_0000usize;
        let base = 0x12_0000usize;

        // Normal in-bounds stack pointer, unaligned by 3 bytes -> rounds up to word alignment.
        let (lo, hi) =
            validated_stack_scan_range(low + 0x103, low, base, false).expect("valid stack range");
        assert_eq!(lo % word, 0);
        assert_eq!(lo, low + 0x100 + word);
        assert_eq!(hi, lo + MAX_STACK_SCAN_BYTES);

        // Near stack_base -> clamps hi to stack_base.
        let (lo2, hi2) =
            validated_stack_scan_range(base - 0x40, low, base, false).expect("near stack base");
        assert_eq!(lo2, base - 0x40);
        assert_eq!(hi2, base);

        // Corrupted rsp below readable_low on non-overflow crash -> refused safely.
        assert_eq!(
            validated_stack_scan_range(low - 0x100, low, base, false),
            None
        );

        // Stack overflow where rsp stepped below readable_low into guard page -> clamps to low.
        let (ov_lo, ov_hi) = validated_stack_scan_range(low - 0x200, low, base, true)
            .expect("stack overflow clamps to committed low");
        assert_eq!(ov_lo, low);
        assert_eq!(ov_hi, low + MAX_STACK_SCAN_BYTES);

        // Degenerate or out-of-range inputs are always refused.
        assert_eq!(validated_stack_scan_range(0, low, base, true), None);
        assert_eq!(validated_stack_scan_range(base, low, base, true), None);
        assert_eq!(
            validated_stack_scan_range(base + 0x10, low, base, true),
            None
        );
        assert_eq!(validated_stack_scan_range(low + 0x10, 0, base, false), None);
        assert_eq!(
            validated_stack_scan_range(low + 0x10, base, low, false),
            None
        );
    }

    #[test]
    fn collect_caller_rvas_filters_to_exec_range_collapses_recursion_and_caps_output() {
        let mod_base = 0x1_0000_0000usize;
        let exec_base = mod_base + 0x1000;
        let exec_end = mod_base + 0x5_0000;
        let fault = mod_base + 0x2400;
        let data_ptr = mod_base + 0x6_0000; // inside image, outside executable range

        let slots = [
            0,
            0x7fff_0000_1234, // foreign module
            fault,            // exact fault PC skipped
            data_ptr,         // .rdata/.data pointer skipped
            mod_base + 0x4100,
            mod_base + 0x4100, // consecutive duplicate collapsed
            mod_base + 0x4100,
            mod_base + 0x4200,
            exec_end,          // exclusive upper bound rejected
            mod_base + 0x4100, // non-consecutive repeat retained (indirect cycle)
            mod_base + 0x1000, // inclusive lower bound accepted
        ];
        let mut out = [0u64; MAX_CALLER_RVAS];
        let n = collect_caller_rvas_from_slots(
            &slots,
            &[mod_base + 0x4050],
            mod_base,
            exec_base,
            exec_end,
            fault,
            &mut out,
        );
        assert_eq!(&out[..n], &[0x4050, 0x4100, 0x4200, 0x4100, 0x1000]);

        // Output is strictly bounded to `out.len()`.
        let many: Vec<usize> = (0..32).map(|i| exec_base + i * 0x20).collect();
        let mut small = [0u64; 4];
        let capped = collect_caller_rvas_from_slots(
            &many,
            &[],
            mod_base,
            exec_base,
            exec_end,
            0,
            &mut small,
        );
        assert_eq!(capped, 4);
        assert_eq!(small, [0x1000, 0x1020, 0x1040, 0x1060]);
    }

    #[test]
    fn parse_pe_exec_range_finds_text_and_ignores_data_sections() {
        let mut hdr = vec![0u8; 512];
        hdr[0] = b'M';
        hdr[1] = b'Z';
        let pe_off = 0x80u32;
        hdr[0x3C..0x40].copy_from_slice(&pe_off.to_le_bytes());
        hdr[0x80..0x84].copy_from_slice(b"PE\0\0");
        // NumberOfSections = 2, SizeOfOptionalHeader = 0xF0
        hdr[0x84 + 2..0x84 + 4].copy_from_slice(&2u16.to_le_bytes());
        hdr[0x84 + 16..0x84 + 18].copy_from_slice(&0xF0u16.to_le_bytes());

        let sec0 = 0x84 + 20 + 0xF0;
        // .text: VA=0x1000, VSize=0x12340, EXEC
        hdr[sec0 + 8..sec0 + 12].copy_from_slice(&0x1_2340u32.to_le_bytes());
        hdr[sec0 + 12..sec0 + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        hdr[sec0 + 36..sec0 + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes());

        let sec1 = sec0 + 40;
        // .rdata: VA=0x14000, VSize=0x8000, READ-ONLY (non-exec)
        hdr[sec1 + 8..sec1 + 12].copy_from_slice(&0x8000u32.to_le_bytes());
        hdr[sec1 + 12..sec1 + 16].copy_from_slice(&0x1_4000u32.to_le_bytes());
        hdr[sec1 + 36..sec1 + 40].copy_from_slice(&0x4000_0040u32.to_le_bytes());

        assert_eq!(parse_pe_exec_range(&hdr), Some((0x1000, 0x1_3340)));

        hdr[0x80] = b'X';
        assert_eq!(parse_pe_exec_range(&hdr), None);
    }

    #[test]
    fn encode_utf16_into_utf8_handles_surrogates_and_clean_truncation() {
        // ASCII + 2-byte 'é' (U+00E9) + 4-byte emoji (U+1F3B5) + unpaired surrogate
        let units: [u16; 6] = [
            u16::from(b'a'),
            0x00E9,
            0xD83C,
            0xDFB5,
            0xD800,
            u16::from(b'z'),
        ];
        let mut full = [0u8; 32];
        let n = encode_utf16_into_utf8(&units, &mut full);
        assert_eq!(std::str::from_utf8(&full[..n]).unwrap(), "aé🎵\u{FFFD}z");

        // 5-byte buffer fits "aé" (1 + 2 = 3 bytes) but NOT the 4-byte emoji; must not split.
        let mut tight = [0u8; 5];
        let m = encode_utf16_into_utf8(&units, &mut tight);
        assert_eq!(m, 3);
        assert_eq!(std::str::from_utf8(&tight[..m]).unwrap(), "aé");
    }

    #[test]
    fn format_native_crash_with_context_roundtrips_omits_empty_and_redacts_thread_name() {
        let meta = sample_meta();
        let mut buf = [0u8; 4096];

        // Empty context omits all optional stack/thread keys for backwards compatibility.
        let plain_len = format_veh_json_into(
            &mut buf,
            &meta,
            STATUS_STACK_OVERFLOW,
            0x7FF8_0000_2400,
            0x7FF8_0000_0000,
        );
        let plain_str = std::str::from_utf8(&buf[..plain_len]).expect("valid utf8");
        assert!(!plain_str.contains("\"thread_name\""));
        assert!(!plain_str.contains("\"stack_base\""));
        assert!(!plain_str.contains("\"stack_limit\""));
        assert!(!plain_str.contains("\"rsp\""));
        assert!(!plain_str.contains("\"caller_rvas\""));
        let plain_parsed = DiagnosticsReport::from_json(&buf[..plain_len]).expect("parse plain");
        let plain_nc = plain_parsed.native_crash.expect("native_crash");
        assert_eq!(plain_nc.thread_name, "");
        assert_eq!(plain_nc.stack_base, 0);
        assert_eq!(plain_nc.stack_limit, 0);
        assert_eq!(plain_nc.rsp, 0);
        assert_eq!(plain_nc.caller_rvas, Vec::<u64>::new());

        // Populated context round-trips through both raw parser and `DiagnosticsReport::to_json`,
        // and `transport::redact_report` scrubs PII from `thread_name` while preserving stack RVAs.
        let rvas = [0x4100u64, 0x8200, 0xC300];
        let mut frame = FrameText::empty();
        frame.set("driver.dll", 0x0012_ab00);
        let ctx = NativeCrashContext {
            thread_name: "audio-worker /Users/alice/session",
            stack_base: 0x0000_00F0_0020_0000,
            stack_limit: 0x0000_00F0_0010_0000,
            rsp: 0x0000_00F0_0010_0040,
            caller_rvas: &rvas,
            accessed_address: Some(0x18),
            crashed_at_ms: u64::MAX / 2,
            stack_frames: &[frame],
        };
        let len = format_native_crash_with_context_into(
            &mut buf,
            &meta,
            STATUS_STACK_OVERFLOW,
            exception_code_name(STATUS_STACK_OVERFLOW),
            0x7FF8_0000_2400,
            0x7FF8_0000_0000,
            &ctx,
        );
        let parsed = DiagnosticsReport::from_json(&buf[..len]).expect("parse rich crash");
        let reserialized = parsed.to_json();
        let reparsed = DiagnosticsReport::from_json(reserialized.as_bytes()).expect("reparse");
        assert_eq!(reparsed, parsed);

        let nc = reparsed.native_crash.as_ref().expect("native_crash");
        assert_eq!(nc.thread_name, "audio-worker /Users/alice/session");
        assert_eq!((nc.rva, nc.fault_address), (0x2400, 0x18));
        assert_eq!(reparsed.detected_at_ms, u64::MAX / 2);
        assert_eq!(reparsed.hang_frames, ["driver.dll+0x12ab00"]);
        assert_eq!(nc.stack_base, 0x0000_00F0_0020_0000);
        assert_eq!(nc.stack_limit, 0x0000_00F0_0010_0000);
        assert_eq!(nc.rsp, 0x0000_00F0_0010_0040);
        assert_eq!(nc.caller_rvas, vec![0x4100, 0x8200, 0xC300]);

        let redacted = transport::redact_report(&reparsed);
        let rnc = redacted.native_crash.as_ref().expect("redacted crash");
        assert_eq!(rnc.thread_name, "audio-worker /Users/<user>/session");
        assert_eq!(rnc.caller_rvas, vec![0x4100, 0x8200, 0xC300]);

        let (_id, envelope) = transport::build_v2_envelope(&reparsed).expect("v2 envelope");
        assert!(!envelope.contains("alice"));
        assert!(envelope.contains("caller_rvas"));
        assert!(envelope.contains("stack_base"));
        assert!(envelope.contains("stack_limit"));
    }
}
