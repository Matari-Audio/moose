//! Unix (Linux / macOS / BSD) counterpart of the Windows VEH: a chained synchronous-fault
//! signal handler that writes a `native-crash-*.json` report when the faulting instruction
//! lies inside this plugin's own shared object.
//!
//! Safety contract (same as the Windows handler):
//! - The module range `[base, end)` is computed once on a cold lifecycle thread
//!   (`dl_iterate_phdr` on ELF, Mach-O load commands on macOS). The handler only does an
//!   integer range check on the program counter read from `ucontext_t`.
//! - Inside the handler: no heap allocation, no locks, no stdio. Only `open`/`write`/`close`
//!   (async-signal-safe) against a pre-published fixed-size snapshot.
//! - The previous handler always runs afterwards. Faults outside our module go straight to
//!   it, so hosts that use `SIGSEGV` internally (JIT/JVM guard pages) keep working.
//! - The handler is never uninstalled: the module is pinned instead, because a handler that
//!   the host chained after ours would otherwise jump into unmapped code.

use std::cell::UnsafeCell;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(not(target_os = "linux"))]
use super::collect_caller_rvas_live;
use super::{
    CANDIDATE_EXTENSION, MAX_CALLER_RVAS, MAX_THREAD_NAME_BYTES, NativeCrashContext,
    VehMetadataSnapshot, address_in_module_range, format_native_crash_with_context_into,
};
#[cfg(target_os = "linux")]
use super::{MAX_STACK_SCAN_BYTES, append_caller_rvas_from_iter, push_caller_rva};

const PATH_CAP: usize = 512;
const OUT_BUF_CAP: usize = 4096;
/// How Darwin marks a signal another process or `raise` sent; Linux uses 0 and below.
const SI_USER_DARWIN: libc::c_int = 0x10001;
/// Synchronous crash signals handled by the Unix crash reporter.
/// Includes `SIGABRT` (abort / fatal assertion / C++ terminate); deliberately excludes `SIGTRAP`
/// so attached debuggers remain undisturbed.
pub(crate) const SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGABRT,
];
/// Maximum distance below a writable stack VMA where a stack-overflow `sp` may land inside a
/// guard region.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
const MAX_OVERFLOW_GUARD_GAP: usize = 1024 * 1024;
/// Fixed chunk size (4 KiB) used for kernel-checked `pipe` stack reads on Linux.
#[cfg(target_os = "linux")]
const SAFE_COPY_CHUNK_BYTES: usize = 4096;
#[cfg(target_os = "linux")]
const SAFE_COPY_CHUNK_WORDS: usize = SAFE_COPY_CHUNK_BYTES / std::mem::size_of::<usize>();
/// Maximum bytes stepped upward from `sp` to skip past a stack-overflow guard page.
#[cfg(target_os = "linux")]
const MAX_GUARD_SKIP_BYTES: usize = 64 * 1024;
/// Hard per-direction cap (16 MiB) when probing Linux thread stack edges via `pipe2`.
/// If either boundary is not reached within this span, stack bounds are omitted rather than
/// reporting a merged multi-thread VMA.
#[cfg(target_os = "linux")]
const MAX_STACK_PROBE_BYTES: usize = 16 * 1024 * 1024;

fn signal_name(signal: libc::c_int, place: Place) -> &'static str {
    match (signal, place) {
        (libc::SIGSEGV, Place::ForeignCode) => "SIGSEGV (outside the plugin)",
        (libc::SIGBUS, Place::ForeignCode) => "SIGBUS (outside the plugin)",
        (libc::SIGILL, Place::ForeignCode) => "SIGILL (outside the plugin)",
        (libc::SIGFPE, Place::ForeignCode) => "SIGFPE (outside the plugin)",
        (libc::SIGABRT, Place::OtherThread) => "SIGABRT (outside a plugin call)",
        (signal, _) => plain_signal_name(signal),
    }
}

/// Where a signal arrived.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In our own code.
    OwnCode,
    /// In other code, inside a call the host made into the plugin.
    ForeignCode,
    /// In other code, on a thread that is not in such a call.
    OtherThread,
}

fn plain_signal_name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGBUS => "SIGBUS",
        libc::SIGILL => "SIGILL",
        libc::SIGFPE => "SIGFPE",
        libc::SIGABRT => "SIGABRT",
        _ => "SIGNAL",
    }
}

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
struct Slot {
    ready: bool,
    path: [u8; PATH_CAP],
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
    os_version: FixedStr<96>,
    gpu_backend: FixedStr<32>,
    gpu_adapter: FixedStr<96>,
    gpu_driver_version: FixedStr<64>,
    last_milestone: FixedStr<48>,
    last_milestone_at_ms: u64,
    started_at_ms: u64,
    module_name: FixedStr<96>,
}

impl Slot {
    const fn empty() -> Self {
        Self {
            ready: false,
            path: [0; PATH_CAP],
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
// SAFETY: `SLOTS` writers are serialized by `SLOT_WRITER_LOCK` and only ever write the slot
// that is not `ACTIVE_SLOT`; `OUT_BUF` is touched only by the one thread that wins `WRITING`;
// `OLD_ACTIONS` is written once under `INSTALL` before any handler can observe it.
unsafe impl<T> Sync for SyncCell<T> {}

static SLOTS: [SyncCell<Slot>; 2] = [
    SyncCell(UnsafeCell::new(Slot::empty())),
    SyncCell(UnsafeCell::new(Slot::empty())),
];
static ACTIVE_SLOT: AtomicUsize = AtomicUsize::new(0);
static SLOT_WRITER_LOCK: Mutex<()> = Mutex::new(());
static PATH_BUF: SyncCell<[u8; PATH_CAP + CANDIDATE_EXTENSION.len() + 1]> = SyncCell(
    UnsafeCell::new([0; PATH_CAP + CANDIDATE_EXTENSION.len() + 1]),
);
static OUT_BUF: SyncCell<[u8; OUT_BUF_CAP]> = SyncCell(UnsafeCell::new([0; OUT_BUF_CAP]));
static THREAD_NAME_BUF: SyncCell<[u8; MAX_THREAD_NAME_BYTES]> =
    SyncCell(UnsafeCell::new([0; MAX_THREAD_NAME_BYTES]));
static CALLER_RVAS_BUF: SyncCell<[u64; MAX_CALLER_RVAS]> =
    SyncCell(UnsafeCell::new([0; MAX_CALLER_RVAS]));
#[cfg(target_os = "linux")]
static MAPS_READ_BUF: SyncCell<[u8; 1024]> = SyncCell(UnsafeCell::new([0; 1024]));
#[cfg(target_os = "linux")]
static MAPS_LINE_BUF: SyncCell<[u8; 128]> = SyncCell(UnsafeCell::new([0; 128]));
#[cfg(target_os = "linux")]
static PAGE_COPY_BUF: SyncCell<[usize; SAFE_COPY_CHUNK_WORDS]> =
    SyncCell(UnsafeCell::new([0; SAFE_COPY_CHUNK_WORDS]));
#[cfg(target_os = "linux")]
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);
static WRITING: AtomicBool = AtomicBool::new(false);
static OWN_BASE: AtomicUsize = AtomicUsize::new(0);
static OWN_END: AtomicUsize = AtomicUsize::new(0);
static OWN_EXEC_BASE: AtomicUsize = AtomicUsize::new(0);
static OWN_EXEC_END: AtomicUsize = AtomicUsize::new(0);
static OWN_NAME: Mutex<FixedStr<96>> = Mutex::new(FixedStr::empty());
static REFCOUNT: Mutex<usize> = Mutex::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static OLD_ACTIONS: SyncCell<[Option<libc::sigaction>; SIGNALS.len()]> =
    SyncCell(UnsafeCell::new([None; SIGNALS.len()]));

fn self_module_anchor() {}

/// `[base, end)` and executable `[exec_base, exec_end)` of the loaded object containing this
/// code, plus its file name.
#[cfg(not(target_vendor = "apple"))]
fn query_own_module() -> Option<(usize, usize, usize, usize, String)> {
    struct Search {
        anchor: usize,
        found: Option<(usize, usize, usize, usize, String)>,
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ELF addresses and sizes fit the pointer width of the process that mapped them"
    )]
    unsafe extern "C" fn visit(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut libc::c_void,
    ) -> libc::c_int {
        // SAFETY: `data` is the `&mut Search` passed below; `info` is valid for this call.
        let (search, info) = unsafe { (&mut *data.cast::<Search>(), &*info) };
        let bias = info.dlpi_addr as usize;
        let mut lo = usize::MAX;
        let mut hi = 0usize;
        let mut exec_lo = usize::MAX;
        let mut exec_hi = 0usize;
        for i in 0..usize::from(info.dlpi_phnum) {
            // SAFETY: `dlpi_phdr` points to `dlpi_phnum` program headers.
            let ph = unsafe { &*info.dlpi_phdr.add(i) };
            if ph.p_type == libc::PT_LOAD {
                let start = bias.wrapping_add(ph.p_vaddr as usize);
                let end = start.wrapping_add(ph.p_memsz as usize);
                lo = lo.min(start);
                hi = hi.max(end);
                if (ph.p_flags & libc::PF_X) != 0 && end > start {
                    exec_lo = exec_lo.min(start);
                    exec_hi = exec_hi.max(end);
                }
            }
        }
        if lo < hi && search.anchor >= lo && search.anchor < hi {
            let name = if info.dlpi_name.is_null() {
                String::new()
            } else {
                // SAFETY: `dlpi_name` is a NUL-terminated C string owned by the loader.
                unsafe { std::ffi::CStr::from_ptr(info.dlpi_name) }
                    .to_string_lossy()
                    .into_owned()
            };
            let (e_lo, e_hi) = if exec_lo < exec_hi {
                (exec_lo, exec_hi)
            } else {
                (lo, hi)
            };
            search.found = Some((lo, hi, e_lo, e_hi, name));
            return 1;
        }
        0
    }
    let mut search = Search {
        anchor: self_module_anchor as *const () as usize,
        found: None,
    };
    // SAFETY: `visit` matches the callback ABI and only reads loader-owned data.
    unsafe {
        libc::dl_iterate_phdr(Some(visit), (&raw mut search).cast());
    }
    search.found
}

/// `[base, end)` and executable `[exec_base, exec_end)` of the loaded Mach-O image containing
/// this code, plus its file name.
#[cfg(target_vendor = "apple")]
fn query_own_module() -> Option<(usize, usize, usize, usize, String)> {
    const LC_SEGMENT_64: u32 = 0x19;
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    let mut info = std::mem::MaybeUninit::<libc::Dl_info>::zeroed();
    // SAFETY: `dladdr` fills `info` for an address inside a loaded image.
    if unsafe { libc::dladdr(self_module_anchor as *const libc::c_void, info.as_mut_ptr()) } == 0 {
        return None;
    }
    // SAFETY: `dladdr` succeeded, so `info` is initialized.
    let info = unsafe { info.assume_init() };
    let base = info.dli_fbase as usize;
    if base == 0 {
        return None;
    }
    // SAFETY: `dli_fbase` is the image's live `mach_header_64`; its load commands follow it
    // (`sizeofcmds` bytes) and stay mapped for the image's lifetime.
    unsafe {
        let header = base as *const u32;
        if *header != MH_MAGIC_64 {
            return None;
        }
        let ncmds = *header.add(4);
        let mut cmd = (base + 32) as *const u8;
        let mut text_vmaddr = None;
        let mut text_vmsize = 0u64;
        let mut max_end = 0u64;
        for _ in 0..ncmds {
            let kind = cmd.cast::<u32>().read_unaligned();
            let size = cmd.add(4).cast::<u32>().read_unaligned() as usize;
            if kind == LC_SEGMENT_64 {
                let name = std::slice::from_raw_parts(cmd.add(8), 16);
                let vmaddr = cmd.add(24).cast::<u64>().read_unaligned();
                let vmsize = cmd.add(32).cast::<u64>().read_unaligned();
                if name.starts_with(b"__TEXT\0") {
                    text_vmaddr = Some(vmaddr);
                    text_vmsize = vmsize;
                }
                if !name.starts_with(b"__PAGEZERO\0") && vmsize > 0 {
                    max_end = max_end.max(vmaddr + vmsize);
                }
            }
            if size == 0 {
                break;
            }
            cmd = cmd.add(size);
        }
        let text = text_vmaddr?;
        let end = base.checked_add(usize::try_from(max_end.checked_sub(text)?).ok()?)?;
        let exec_end = usize::try_from(text_vmsize)
            .ok()
            .and_then(|sz| base.checked_add(sz))
            .map_or(end, |e| e.min(end));
        let exec_end = if exec_end > base { exec_end } else { end };
        let name = if info.dli_fname.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(info.dli_fname)
                .to_string_lossy()
                .into_owned()
        };
        Some((base, end, base, exec_end, name))
    }
}

/// Reference-counted claim on the crash handler. Installs it once per process.
pub(crate) fn acquire_veh() {
    {
        let mut rc = REFCOUNT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *rc = rc.saturating_add(1);
    }
    if INSTALLED.load(Ordering::Acquire) {
        return;
    }
    let _guard = SLOT_WRITER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if INSTALLED.load(Ordering::Acquire) {
        return;
    }
    let Some((base, end, exec_base, exec_end, path)) = query_own_module() else {
        return;
    };
    OWN_BASE.store(base, Ordering::Release);
    OWN_END.store(end, Ordering::Release);
    OWN_EXEC_BASE.store(exec_base, Ordering::Release);
    OWN_EXEC_END.store(exec_end, Ordering::Release);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `sysconf(_SC_PAGESIZE)` is a standard read-only query on a cold thread.
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if let Ok(ps_usize) = usize::try_from(ps)
            && ps_usize >= 4096
            && ps_usize.is_power_of_two()
        {
            PAGE_SIZE.store(ps_usize, Ordering::Release);
        }
    }
    let base_name = path.rsplit('/').next().unwrap_or(&path).to_owned();
    OWN_NAME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set(&base_name);
    // The handler stays installed for the life of the process, so its code must stay mapped.
    if !crate::tasks::pin_module_for_shared_workers() {
        return;
    }

    // SAFETY: `sigaction` is the documented way to install a handler; `OLD_ACTIONS` is only
    // written here, under `SLOT_WRITER_LOCK`. Every old action is known before our handler can
    // run; one that another library changed in between replaces it right after.
    unsafe {
        let old = &mut *OLD_ACTIONS.0.get();
        for (i, &sig) in SIGNALS.iter().enumerate() {
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &raw mut prev) == 0 {
                old[i] = Some(prev);
            }
        }
        for (i, &sig) in SIGNALS.iter().enumerate() {
            if old[i].is_none() {
                continue;
            }
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = handler as *const () as usize;
            act.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&raw mut act.sa_mask);
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, &raw const act, &raw mut prev) == 0
                && old[i].is_some_and(|known| known.sa_sigaction != prev.sa_sigaction)
            {
                old[i] = Some(prev);
            }
        }
    }
    INSTALLED.store(true, Ordering::Release);
}

/// Releases one claim. When the last session ends, the handler stops writing reports (it
/// stays installed and keeps chaining; see the module docs).
pub(crate) fn release_veh() {
    let mut rc = REFCOUNT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *rc = rc.saturating_sub(1);
    if *rc == 0 {
        let _guard = SLOT_WRITER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if WRITING.load(Ordering::SeqCst) {
            // A crash handler may be reading either slot.
            return;
        }
        let cur = ACTIVE_SLOT.load(Ordering::Relaxed);
        let next = 1 - cur;
        // SAFETY: writers are serialized and `next` is not the published slot.
        unsafe {
            *SLOTS[next].0.get() = Slot::empty();
        }
        ACTIVE_SLOT.store(next, Ordering::SeqCst);
    }
}

/// Publishes fresh metadata and the destination crash file path (cold threads only).
pub(crate) fn publish_veh_snapshot(crash_file_path: &Path, meta: &VehMetadataSnapshot<'_>) {
    let path = crash_file_path.as_os_str().as_bytes();
    if path.is_empty() || path.len() + 1 > PATH_CAP || path.contains(&0) {
        return;
    }
    let _guard = SLOT_WRITER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut slot = Slot::empty();
    slot.path[..path.len()].copy_from_slice(path);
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
        slot.module_name = *OWN_NAME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    } else {
        slot.module_name.set(meta.module_name);
    }
    slot.ready = true;
    if WRITING.load(Ordering::SeqCst) {
        // A crash handler is reading the published slot, which the publish after this one would
        // overwrite.
        return;
    }
    let next = 1 - ACTIVE_SLOT.load(Ordering::SeqCst);
    // SAFETY: writers are serialized and `next` is not the published slot.
    unsafe {
        *SLOTS[next].0.get() = slot;
    }
    ACTIVE_SLOT.store(next, Ordering::SeqCst);
}

#[derive(Clone, Copy, Default)]
struct FaultRegs {
    pc: usize,
    sp: usize,
    #[cfg(not(target_os = "linux"))]
    fp: usize,
    lr: usize,
}

/// Registers at the fault, read from the signal's `ucontext_t`.
///
/// # Safety
/// `uc` must be the third argument the kernel passed to an `SA_SIGINFO` handler.
#[allow(
    unused_variables,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
unsafe fn fault_regs(uc: *mut libc::c_void) -> FaultRegs {
    if uc.is_null() {
        return FaultRegs::default();
    }
    let uc = uc.cast::<libc::ucontext_t>();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // SAFETY: per the function contract.
        return unsafe {
            let gregs = &(*uc).uc_mcontext.gregs;
            FaultRegs {
                pc: gregs[libc::REG_RIP as usize] as usize,
                sp: gregs[libc::REG_RSP as usize] as usize,
                lr: 0,
            }
        };
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        // SAFETY: per the function contract.
        return unsafe {
            let mc = &(*uc).uc_mcontext;
            FaultRegs {
                pc: mc.pc as usize,
                sp: mc.sp as usize,
                lr: mc.regs[30] as usize,
            }
        };
    }
    #[cfg(all(target_vendor = "apple", target_arch = "x86_64"))]
    {
        // SAFETY: per the function contract; `uc_mcontext` points at the saved thread state.
        return unsafe {
            let ss = &(*(*uc).uc_mcontext).__ss;
            FaultRegs {
                pc: ss.__rip as usize,
                sp: ss.__rsp as usize,
                fp: ss.__rbp as usize,
                lr: 0,
            }
        };
    }
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        // SAFETY: per the function contract; `uc_mcontext` points at the saved thread state.
        return unsafe {
            let ss = &(*(*uc).uc_mcontext).__ss;
            FaultRegs {
                pc: ss.__pc as usize,
                sp: ss.__sp as usize,
                fp: ss.__fp as usize,
                lr: ss.__lr as usize,
            }
        };
    }
    #[allow(unreachable_code)]
    FaultRegs::default()
}

/// Parses one line of Linux `/proc/self/maps` (`start-end perms ...`) with zero allocation.
/// Returns `(start, end, readable, writable)`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_maps_vma_line(line: &[u8]) -> Option<(usize, usize, bool, bool)> {
    fn parse_hex(bytes: &[u8]) -> Option<usize> {
        if bytes.is_empty() {
            return None;
        }
        let mut acc = 0usize;
        for &b in bytes {
            let digit = match b {
                b'0'..=b'9' => usize::from(b - b'0'),
                b'a'..=b'f' => usize::from(b - b'a') + 10,
                b'A'..=b'F' => usize::from(b - b'A') + 10,
                _ => return None,
            };
            acc = acc.checked_shl(4)?.checked_add(digit)?;
        }
        Some(acc)
    }

    let dash = line.iter().position(|&b| b == b'-')?;
    let rest = &line[dash + 1..];
    let space = rest.iter().position(|&b| b == b' ')?;
    let start = parse_hex(&line[..dash])?;
    let end = parse_hex(&rest[..space])?;
    if end <= start {
        return None;
    }
    let perms = &rest[space + 1..];
    if perms.len() < 2 {
        return None;
    }
    Some((start, end, perms[0] == b'r', perms[1] == b'w'))
}

/// Async-signal-safe thread name capture into `buf`. Returns valid UTF-8 byte count.
fn capture_thread_name(buf: &mut [u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    #[cfg(target_os = "linux")]
    {
        // `PR_GET_NAME` writes at most 16 bytes (15 chars + NUL) via a direct syscall.
        let mut tmp = [0u8; 16];
        // SAFETY: `PR_GET_NAME` writes <= 16 bytes to `tmp` with zero heap allocation.
        if unsafe { libc::prctl(libc::PR_GET_NAME, tmp.as_mut_ptr(), 0, 0, 0) } != 0 {
            return 0;
        }
        let raw_len = tmp.iter().position(|&b| b == 0).unwrap_or(tmp.len());
        let mut n = raw_len.min(buf.len());
        while n > 0 && std::str::from_utf8(&tmp[..n]).is_err() {
            n -= 1;
        }
        buf[..n].copy_from_slice(&tmp[..n]);
        n
    }
    #[cfg(target_vendor = "apple")]
    {
        buf.fill(0);
        // SAFETY: `pthread_getname_np(pthread_self(), ...)` copies into caller-owned `buf`
        // without allocating.
        if unsafe {
            libc::pthread_getname_np(libc::pthread_self(), buf.as_mut_ptr().cast(), buf.len())
        } != 0
        {
            return 0;
        }
        let mut n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        while n > 0 && std::str::from_utf8(&buf[..n]).is_err() {
            n -= 1;
        }
        n
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = buf;
        0
    }
}

/// Async-signal-safe stack bounds lookup returning `(stack_limit, stack_base, readable_low,
/// allow_below_readable_low)`.
///
/// # Safety
/// On Linux, caller must hold exclusive access via `WRITING` (uses static scratch buffers).
unsafe fn capture_stack_bounds(sp: usize) -> (usize, usize, usize, bool) {
    if sp == 0 {
        return (0, 0, 0, false);
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `open`, `read`, and `close` are POSIX async-signal-safe; caller holds
        // exclusive access to `MAPS_READ_BUF` and `MAPS_LINE_BUF` via `WRITING`.
        unsafe {
            let fd = libc::open(
                c"/proc/self/maps".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            );
            if fd < 0 {
                return (0, 0, 0, false);
            }
            let read_buf = &mut *MAPS_READ_BUF.0.get();
            let line_buf = &mut *MAPS_LINE_BUF.0.get();
            let mut line_len = 0usize;
            let mut best_above: Option<(usize, usize)> = None;
            let mut exact: Option<(usize, usize)> = None;

            loop {
                let n = libc::read(fd, read_buf.as_mut_ptr().cast(), read_buf.len());
                if n <= 0 {
                    break;
                }
                #[allow(clippy::cast_sign_loss)]
                let chunk = &read_buf[..n as usize];
                for &b in chunk {
                    if b == b'\n' {
                        if let Some((start, end, readable, writable)) =
                            parse_proc_maps_vma_line(&line_buf[..line_len])
                        {
                            if readable && sp >= start && sp < end {
                                exact = Some((start, end));
                                break;
                            }
                            if readable
                                && writable
                                && start > sp
                                && start.saturating_sub(sp) <= MAX_OVERFLOW_GUARD_GAP
                                && best_above.is_none_or(|(prev, _)| start < prev)
                            {
                                best_above = Some((start, end));
                            }
                        }
                        line_len = 0;
                    } else if line_len < line_buf.len() {
                        line_buf[line_len] = b;
                        line_len += 1;
                    }
                }
                if exact.is_some() {
                    break;
                }
            }
            if exact.is_none()
                && line_len > 0
                && let Some((start, end, readable, writable)) =
                    parse_proc_maps_vma_line(&line_buf[..line_len])
            {
                if readable && sp >= start && sp < end {
                    exact = Some((start, end));
                } else if readable
                    && writable
                    && start > sp
                    && start.saturating_sub(sp) <= MAX_OVERFLOW_GUARD_GAP
                    && best_above.is_none_or(|(prev, _)| start < prev)
                {
                    best_above = Some((start, end));
                }
            }
            let _ = libc::close(fd);
            if let Some((lo, hi)) = exact {
                return (lo, hi, lo, false);
            }
            if let Some((lo, hi)) = best_above {
                return (lo, hi, lo, true);
            }
            (0, 0, 0, false)
        }
    }
    #[cfg(target_vendor = "apple")]
    {
        // SAFETY: `pthread_get_stackaddr_np` and `pthread_get_stacksize_np` read directly
        // from the current `pthread_t` with zero allocation and zero locks.
        unsafe {
            let self_thread = libc::pthread_self();
            let base = libc::pthread_get_stackaddr_np(self_thread) as usize;
            let size = libc::pthread_get_stacksize_np(self_thread);
            if base == 0 || size == 0 || size > base {
                return (0, 0, 0, false);
            }
            let limit = base - size;
            let overflow = sp < limit && limit.saturating_sub(sp) <= MAX_OVERFLOW_GUARD_GAP;
            (limit, base, limit, overflow)
        }
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        (0, 0, 0, false)
    }
}

/// The address a memory fault touched. Linux reports no address for a general protection fault
/// (`SI_KERNEL`) or a signal another process sent, so those give `None` instead of a false null.
///
/// # Safety
/// `info` must be null or the `siginfo_t` of the signal being handled.
unsafe fn accessed_address(sig: libc::c_int, info: *const libc::siginfo_t) -> Option<u64> {
    const SI_KERNEL: libc::c_int = 0x80;
    if info.is_null() || !matches!(sig, libc::SIGSEGV | libc::SIGBUS) {
        return None;
    }
    // SAFETY: per the function contract; memory-fault signals fill `si_addr`.
    let (code, address) = unsafe { ((*info).si_code, (*info).si_addr()) };
    (code > 0 && code != SI_KERNEL && code != SI_USER_DARWIN).then_some(address as usize as u64)
}

extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid `ucontext_t` to `SA_SIGINFO` handlers.
    let regs = unsafe { fault_regs(uc) };
    let base = OWN_BASE.load(Ordering::Acquire);
    let end = OWN_END.load(Ordering::Acquire);
    let pc_in_ours = address_in_module_range(regs.pc, base, end);
    // `SIGABRT` (`abort()` / `std::process::abort()`) typically delivers with `pc` inside libc or
    // `libsystem_kernel`, so we allow `write_report` to verify whether any caller frame on the
    // aborting thread's stack belongs to our module before writing a report.
    // Hosts raise and handle faults of their own (a Java null check), so any other foreign fault
    // costs them only these reads unless it happened inside one of our calls.
    let known = base != 0 && end > base;
    let foreign_wanted =
        sig == libc::SIGABRT || (!super::candidate_pending() && super::in_plugin_call());
    if super::reports_allowed()
        && (pc_in_ours || (known && foreign_wanted))
        && WRITING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        // SAFETY: the kernel passes a valid `siginfo_t` to `SA_SIGINFO` handlers.
        let accessed = unsafe { accessed_address(sig, info) };
        let wrote = write_report(sig, regs, base, end, pc_in_ours, accessed);
        let candidate = wrote && !pc_in_ours && sig != libc::SIGABRT;
        if candidate {
            super::CANDIDATE_THREAD.store(super::current_thread(), Ordering::Release);
        }
        // Another handler may recover from a foreign fault, so a later one can still be saved.
        if candidate || !wrote {
            WRITING.store(false, Ordering::SeqCst);
        }
    }
    // SAFETY: `info`/`uc` are forwarded unchanged to the previous handler.
    unsafe { chain(sig, info, uc) };
}

/// Copies `SAFE_COPY_CHUNK_BYTES` from `addr` into `dst` via a kernel `pipe` (`write` +
/// `read`), returning `false` on `EFAULT` without ever raising `SIGSEGV`.
///
/// Linux 6.13+ / glibc 2.42+ install thread-stack guard pages with `madvise(MADV_GUARD_INSTALL)`,
/// which does not split adjacent thread-stack VMAs in `/proc/self/maps`. Routing stack reads
/// through `write(pipe_w, ...)` lets the kernel's `copy_from_user` detect `MADV_GUARD_INSTALL`,
/// `PROT_NONE`, and unmapped pages cleanly and async-signal-safely.
#[cfg(target_os = "linux")]
fn safe_copy_chunk_via_pipe(
    pipe_r: libc::c_int,
    pipe_w: libc::c_int,
    addr: usize,
    dst: &mut [usize; SAFE_COPY_CHUNK_WORDS],
) -> bool {
    let mut written = 0usize;
    while written < SAFE_COPY_CHUNK_BYTES {
        // SAFETY: `write` is POSIX async-signal-safe; the kernel validates `addr + written`
        // and returns `-1` (`EFAULT`) rather than faulting on unmapped or guard pages.
        let n = unsafe {
            libc::write(
                pipe_w,
                (addr + written) as *const libc::c_void,
                SAFE_COPY_CHUNK_BYTES - written,
            )
        };
        if n <= 0 {
            // Drain any partial bytes left in the pipe so subsequent probes stay aligned.
            let mut rem = written;
            while rem > 0 {
                let take = rem.min(SAFE_COPY_CHUNK_BYTES);
                // SAFETY: `dst` has size `SAFE_COPY_CHUNK_BYTES`.
                let r = unsafe { libc::read(pipe_r, dst.as_mut_ptr().cast(), take) };
                if r <= 0 {
                    break;
                }
                #[allow(clippy::cast_sign_loss)]
                {
                    rem = rem.saturating_sub(r as usize);
                }
            }
            return false;
        }
        #[allow(clippy::cast_sign_loss)]
        {
            written += n as usize;
        }
    }

    let mut read_total = 0usize;
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();
    while read_total < SAFE_COPY_CHUNK_BYTES {
        // SAFETY: `dst_bytes.add(read_total)` stays inside `dst` (`SAFE_COPY_CHUNK_BYTES`).
        let r = unsafe {
            libc::read(
                pipe_r,
                dst_bytes.add(read_total).cast(),
                SAFE_COPY_CHUNK_BYTES - read_total,
            )
        };
        if r <= 0 {
            return false;
        }
        #[allow(clippy::cast_sign_loss)]
        {
            read_total += r as usize;
        }
    }
    true
}

/// Probes whether 1 byte at `addr` is readable via kernel `copy_from_user` (`write` + `read`
/// on a pipe), returning `false` on `EFAULT` (`MADV_GUARD_INSTALL`, `PROT_NONE`, or unmapped)
/// without ever raising `SIGSEGV`.
#[cfg(target_os = "linux")]
fn probe_page_readable_via_pipe(pipe_r: libc::c_int, pipe_w: libc::c_int, addr: usize) -> bool {
    // SAFETY: `write` is POSIX async-signal-safe; the kernel validates `addr` and returns
    // `-1` (`EFAULT`) rather than faulting on unmapped or guard pages.
    if unsafe { libc::write(pipe_w, addr as *const libc::c_void, 1) } != 1 {
        return false;
    }
    let mut byte = 0u8;
    // SAFETY: `byte` is 1 byte of writable stack storage; `read` drains the 1 byte written.
    let _ = unsafe { libc::read(pipe_r, (&raw mut byte).cast(), 1) };
    true
}

#[cfg(target_os = "linux")]
struct LinuxStackProbe {
    first_page: usize,
    base_page: usize,
    reported_limit: usize,
    reported_base: usize,
    scan_upper: usize,
}

/// Probes downward and upward 1 byte per page from `sp` via a pipe to recover this thread's
/// exact `(stack_limit, stack_base)` even across glibc 2.42+ `MADV_GUARD_INSTALL` merged VMAs.
/// Returns `None` if no readable page exists at or just above `sp`.
#[cfg(target_os = "linux")]
fn probe_linux_stack_bounds_via_pipe(
    pipe_r: libc::c_int,
    pipe_w: libc::c_int,
    sp: usize,
    vma_lo: usize,
    vma_hi: usize,
    page_size: usize,
) -> Option<LinuxStackProbe> {
    let page_mask = page_size - 1;
    let base_page = sp & !page_mask;
    let max_guard_steps = (MAX_GUARD_SKIP_BYTES / page_size).max(1);

    // 1. Locate the lowest readable page at or just above `sp`. On a stack overflow, `sp` may
    //    land inside a `MADV_GUARD_INSTALL` or `PROT_NONE` guard page; stepping upward finds
    //    the exact bottom of the live stack without faulting.
    let mut first_page = 0usize;
    for step in 0..max_guard_steps {
        let Some(candidate) = step
            .checked_mul(page_size)
            .and_then(|off| base_page.checked_add(off))
        else {
            break;
        };
        if vma_hi != 0 && candidate >= vma_hi {
            break;
        }
        if probe_page_readable_via_pipe(pipe_r, pipe_w, candidate) {
            first_page = candidate;
            break;
        }
    }
    if first_page == 0 {
        return None;
    }

    let max_steps = MAX_STACK_PROBE_BYTES / page_size;
    // 2. Probe downward 1 byte per page to locate this thread's lower guard/VMA edge.
    //    Stopping at `vma_lo` avoids probing below a `VM_GROWSDOWN` main `[stack]` VMA.
    let (found_low, exact_limit) = if first_page > base_page {
        (true, first_page)
    } else {
        let mut found = false;
        let mut limit = 0usize;
        for step in 1..=max_steps {
            let Some(cur) = step
                .checked_mul(page_size)
                .and_then(|off| first_page.checked_sub(off))
            else {
                break;
            };
            if vma_lo != 0 && cur < vma_lo {
                found = true;
                limit = vma_lo;
                break;
            }
            if !probe_page_readable_via_pipe(pipe_r, pipe_w, cur) {
                found = true;
                limit = cur.saturating_add(page_size);
                break;
            }
        }
        (found, limit)
    };

    // 3. Probe upward 1 byte per page to locate this thread's upper edge (either the next
    //    thread's `MADV_GUARD_INSTALL` guard page or the top of the enclosing VMA).
    let mut found_high = false;
    let mut exact_base = 0usize;
    for step in 1..=max_steps {
        let Some(cur) = step
            .checked_mul(page_size)
            .and_then(|off| first_page.checked_add(off))
        else {
            break;
        };
        if vma_hi != 0 && cur >= vma_hi {
            found_high = true;
            exact_base = vma_hi;
            break;
        }
        if !probe_page_readable_via_pipe(pipe_r, pipe_w, cur) {
            found_high = true;
            exact_base = cur;
            break;
        }
    }

    let (reported_limit, reported_base) = if found_low
        && found_high
        && exact_base > exact_limit
        && exact_base - exact_limit <= MAX_STACK_PROBE_BYTES
    {
        (exact_limit, exact_base)
    } else {
        (0, 0)
    };
    let scan_upper = if found_high {
        exact_base
    } else if vma_hi != 0 {
        vma_hi
    } else {
        usize::MAX
    };

    Some(LinuxStackProbe {
        first_page,
        base_page,
        reported_limit,
        reported_base,
        scan_upper,
    })
}

/// Safely resolves exact per-thread stack bounds and scans bounded in-module caller RVAs on
/// Linux via `pipe2` + `write`/`read`.
///
/// # Safety
/// Caller must hold exclusive access via `WRITING` (uses `PAGE_COPY_BUF`).
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
unsafe fn scan_stack_linux_safe(
    regs: FaultRegs,
    vma_lo: usize,
    vma_hi: usize,
    module_base: usize,
    exec_base: usize,
    exec_end: usize,
    out: &mut [u64],
) -> (usize, usize, usize) {
    let mut count = 0usize;
    if regs.lr != 0 {
        push_caller_rva(
            regs.lr,
            module_base,
            exec_base,
            exec_end,
            regs.pc,
            out,
            &mut count,
            0,
        );
    }
    if regs.sp == 0 || (vma_hi != 0 && regs.sp >= vma_hi) {
        return (0, 0, count);
    }

    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `pipe2` is a direct kernel syscall with zero heap allocation.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return (0, 0, count);
    }
    let (pipe_r, pipe_w) = (fds[0], fds[1]);
    let page_size = PAGE_SIZE.load(Ordering::Acquire).max(4096);

    let mut reported_limit = 0usize;
    let mut reported_base = 0usize;

    if let Some(probe) =
        probe_linux_stack_bounds_via_pipe(pipe_r, pipe_w, regs.sp, vma_lo, vma_hi, page_size)
    {
        reported_limit = probe.reported_limit;
        reported_base = probe.reported_base;

        let word = std::mem::size_of::<usize>();
        let word_mask = word - 1;
        let scan_start = if probe.first_page > probe.base_page {
            probe.first_page
        } else {
            regs.sp.saturating_add(word_mask) & !word_mask
        };
        let chunk_mask = SAFE_COPY_CHUNK_BYTES - 1;
        let first_chunk = scan_start & !chunk_mask;

        // SAFETY: caller holds exclusive access via `WRITING`.
        let page_buf = unsafe { &mut *PAGE_COPY_BUF.0.get() };
        let lr_prefix = count;
        let max_chunks = MAX_STACK_SCAN_BYTES / SAFE_COPY_CHUNK_BYTES;
        for chunk_idx in 0..max_chunks {
            let Some(chunk_addr) = chunk_idx
                .checked_mul(SAFE_COPY_CHUNK_BYTES)
                .and_then(|off| first_chunk.checked_add(off))
            else {
                break;
            };
            if chunk_addr >= probe.scan_upper {
                break;
            }
            if !safe_copy_chunk_via_pipe(pipe_r, pipe_w, chunk_addr, page_buf) {
                break;
            }
            let start_word = scan_start.saturating_sub(chunk_addr) / word;
            let end_word = probe
                .scan_upper
                .saturating_sub(chunk_addr)
                .min(SAFE_COPY_CHUNK_BYTES)
                / word;
            if start_word < end_word && end_word <= page_buf.len() {
                append_caller_rvas_from_iter(
                    page_buf[start_word..end_word].iter().copied(),
                    module_base,
                    exec_base,
                    exec_end,
                    regs.pc,
                    out,
                    &mut count,
                    lr_prefix,
                );
            }
            if count >= out.len() {
                break;
            }
        }
    }

    // SAFETY: `pipe_r` and `pipe_w` were opened by `pipe2` above; `close` is async-signal-safe.
    unsafe {
        let _ = libc::close(pipe_r);
        let _ = libc::close(pipe_w);
    }
    (reported_limit, reported_base, count)
}

#[allow(clippy::too_many_lines)]
fn write_report(
    sig: libc::c_int,
    regs: FaultRegs,
    base: usize,
    end: usize,
    pc_in_ours: bool,
    accessed_address: Option<u64>,
) -> bool {
    let idx = ACTIVE_SLOT.load(Ordering::SeqCst);
    // SAFETY: `idx` is 0 or 1 and the published slot is never written while active.
    let slot = unsafe { &*SLOTS[idx].0.get() };
    if !slot.ready || slot.path[0] == 0 {
        return false;
    }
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

    // SAFETY: `WRITING` CAS gives this thread sole access to static scratch buffers.
    let name_buf = unsafe { &mut *THREAD_NAME_BUF.0.get() };
    let name_len = capture_thread_name(name_buf);
    let thread_name = std::str::from_utf8(&name_buf[..name_len]).unwrap_or("");

    // SAFETY: `WRITING` CAS gives this thread sole access to `/proc/self/maps` scratch buffers.
    let (vma_limit, vma_base, readable_low, allow_below_low) =
        unsafe { capture_stack_bounds(regs.sp) };
    let exec_base = OWN_EXEC_BASE.load(Ordering::Acquire);
    let exec_end = OWN_EXEC_END.load(Ordering::Acquire);
    let (scan_exec_base, scan_exec_end) = if exec_base != 0 && exec_end > exec_base {
        (exec_base, exec_end)
    } else {
        (base, end)
    };

    // SAFETY: `WRITING` CAS gives sole access to `CALLER_RVAS_BUF`.
    let caller_rvas_buf = unsafe { &mut *CALLER_RVAS_BUF.0.get() };
    #[cfg(target_os = "linux")]
    let (stack_limit, stack_base, caller_count) = {
        let _ = (readable_low, allow_below_low);
        // SAFETY: `WRITING` CAS gives sole access to `PAGE_COPY_BUF`; all memory reads go
        // through kernel-validated `pipe2` + `write`/`read`.
        unsafe {
            scan_stack_linux_safe(
                regs,
                vma_limit,
                vma_base,
                base,
                scan_exec_base,
                scan_exec_end,
                caller_rvas_buf,
            )
        }
    };
    #[cfg(not(target_os = "linux"))]
    let (stack_limit, stack_base, caller_count) = {
        // SAFETY: `[readable_low, vma_base)` is the current pthread's stack region.
        let count = unsafe {
            collect_caller_rvas_live(
                regs.sp,
                regs.fp,
                regs.lr,
                readable_low,
                vma_base,
                allow_below_low,
                base,
                scan_exec_base,
                scan_exec_end,
                regs.pc,
                caller_rvas_buf,
            )
        };
        (vma_limit, vma_base, count)
    };
    // Outside our code, only write a report if at least one caller frame on this thread's stack
    // lies inside our own module's executable code. A stack also holds old return addresses, so
    // the name says whether an abort happened inside a plugin call.
    if !pc_in_ours && caller_count == 0 {
        return false;
    }
    let place = if pc_in_ours {
        Place::OwnCode
    } else if super::in_plugin_call() {
        Place::ForeignCode
    } else {
        Place::OtherThread
    };
    let fault_pc = if pc_in_ours {
        regs.pc as u64
    } else {
        (base as u64).saturating_add(caller_rvas_buf[0])
    };
    let crash_ctx = NativeCrashContext {
        thread_name,
        stack_base: stack_base as u64,
        stack_limit: stack_limit as u64,
        rsp: regs.sp as u64,
        caller_rvas: &caller_rvas_buf[..caller_count],
        accessed_address,
        crashed_at_ms: now_unix_ms(),
        stack_frames: &[],
    };

    // SAFETY: the `WRITING` CAS gives this thread sole access to `OUT_BUF`.
    let out = unsafe { &mut *OUT_BUF.0.get() };
    #[allow(clippy::cast_sign_loss)]
    let len = format_native_crash_with_context_into(
        out,
        &meta,
        sig as u32,
        signal_name(sig, place),
        fault_pc,
        base as u64,
        &crash_ctx,
    );
    if len == 0 {
        return false;
    }
    // SAFETY: the `WRITING` CAS gives this thread sole access to `PATH_BUF`.
    let path = unsafe { &mut *PATH_BUF.0.get() };
    path[..PATH_CAP].copy_from_slice(&slot.path);
    if !pc_in_ours && sig != libc::SIGABRT {
        let end = path.iter().position(|&byte| byte == 0).unwrap_or(0);
        path[end] = b'.';
        path[end + 1..=end + CANDIDATE_EXTENSION.len()]
            .copy_from_slice(CANDIDATE_EXTENSION.as_bytes());
        path[end + 1 + CANDIDATE_EXTENSION.len()] = 0;
    }
    // SAFETY: `path` is NUL-terminated (`slot.path` is shorter than `PATH_CAP`); `open`, `write`
    // and `close` are async-signal-safe.
    unsafe {
        let fd = libc::open(
            path.as_ptr().cast(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        );
        if fd < 0 {
            return false;
        }
        let mut done = 0usize;
        while done < len {
            let n = libc::write(fd, out.as_ptr().add(done).cast(), len - done);
            if n <= 0 {
                break;
            }
            #[allow(clippy::cast_sign_loss)]
            {
                done += n as usize;
            }
        }
        let _ = libc::close(fd);
        done == len
    }
}

/// `clock_gettime` is async-signal-safe.
fn now_unix_ms() -> u64 {
    // SAFETY: `timespec` is plain data.
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: fills the given value.
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &raw mut now) };
    let seconds = u64::try_from(now.tv_sec).unwrap_or(0);
    seconds * 1_000 + u64::try_from(now.tv_nsec).unwrap_or(0) / 1_000_000
}

/// Gives `sig` its default action.
///
/// # Safety
/// Our handler no longer sees `sig` after this.
unsafe fn restore_default(sig: libc::c_int) {
    // SAFETY: plain data and POSIX async-signal-safe calls.
    unsafe {
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut dfl.sa_mask);
        let _ = libc::sigaction(sig, &raw const dfl, std::ptr::null_mut());
    }
}

/// Hands the signal to whatever was installed before us.
///
/// # Safety
/// Must only be called from [`handler`] with its own arguments.
unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    let Some(i) = SIGNALS.iter().position(|&s| s == sig) else {
        return;
    };
    // SAFETY: `OLD_ACTIONS` is immutable once `INSTALLED` is set (before this handler exists).
    let Some(old) = (unsafe { (*OLD_ACTIONS.0.get())[i] }) else {
        return;
    };
    let target = old.sa_sigaction;
    // SAFETY: the kernel passes a valid `siginfo_t` to `SA_SIGINFO` handlers.
    let by_software =
        info.is_null() || unsafe { (*info).si_code <= 0 || (*info).si_code == SI_USER_DARWIN };
    if target == libc::SIG_DFL || target == libc::SIG_IGN {
        if target == libc::SIG_IGN && (sig == libc::SIGABRT || by_software) {
            return;
        }
        // Restore the default action and return: for hardware traps the faulting instruction
        // re-executes. A signal that `raise`, `abort` or another process sent does not come back
        // by itself, so unblock it and raise it again; the process ends as it would without us.
        // SAFETY: `sigaction`, `sigemptyset`, `sigaddset`, `sigprocmask`, `raise` are POSIX
        // async-signal-safe.
        unsafe {
            restore_default(sig);
            if sig == libc::SIGABRT || by_software {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&raw mut set);
                libc::sigaddset(&raw mut set, sig);
                let _ = libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
                let _ = libc::raise(sig);
            }
        }
        return;
    }
    if old.sa_flags & libc::SA_RESETHAND != 0 {
        // A one-shot handler returns to let the default action end the process. Installed by
        // itself, the kernel would have removed it before the call.
        // SAFETY: `restore_default` is async-signal-safe.
        unsafe { restore_default(sig) };
    }
    if old.sa_flags & libc::SA_SIGINFO != 0 {
        // SAFETY: `target` is the previous `SA_SIGINFO` handler's address.
        let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
            unsafe { std::mem::transmute(target) };
        f(sig, info, uc);
    } else {
        // SAFETY: `target` is the previous plain handler's address.
        let f: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(target) };
        f(sig);
    }
}

#[cfg(test)]
mod tests {
    use crate::diagnostics::{SessionGuard, SessionInfo};
    use crate::info::HostFormat;

    const CHILD_ENV: &str = "MOOSE_TEST_SEGV_CHILD_DIR";
    const TEST_NAME: &str =
        "diagnostics::veh::unix_impl::tests::a_segfault_in_our_code_leaves_a_native_crash_report";
    const OVERFLOW_CHILD_ENV: &str = "MOOSE_TEST_STACK_OVERFLOW_CHILD_DIR";
    const OVERFLOW_TEST_NAME: &str = "diagnostics::veh::unix_impl::tests::a_stack_overflow_in_our_code_captures_stack_bounds_rsp_and_caller_rvas";
    #[cfg(target_os = "linux")]
    const NEIGHBORS_CHILD_ENV: &str = "MOOSE_TEST_NEIGHBOR_BOUNDS_CHILD_DIR";
    #[cfg(target_os = "linux")]
    const NEIGHBORS_TEST_NAME: &str = "diagnostics::veh::unix_impl::tests::neighboring_threads_report_exact_stack_bounds_not_merged_vma";

    #[inline(never)]
    fn trigger_null_write() -> usize {
        // SAFETY: deliberately faults in a child test process so the handler under test runs.
        unsafe { std::ptr::null_mut::<u8>().write_volatile(1) };
        std::hint::black_box(1)
    }

    #[inline(never)]
    fn nested_fault_caller(depth: usize) -> usize {
        if depth == 0 {
            return std::hint::black_box(trigger_null_write()) + 1;
        }
        std::hint::black_box(nested_fault_caller(depth - 1)) + 1
    }

    #[inline(never)]
    #[allow(unconditional_recursion)]
    fn recurse_until_stack_overflow(depth: usize) -> usize {
        let mut frame = [0u8; 4096];
        let bytes = depth.to_le_bytes();
        frame[0] = bytes[0];
        frame[4095] = bytes[1];
        let v = usize::from(std::hint::black_box(frame[0]));
        std::hint::black_box(recurse_until_stack_overflow(depth.wrapping_add(1))) + v
    }

    #[test]
    fn a_segfault_in_our_code_leaves_a_native_crash_report() {
        if let Some(dir) = std::env::var_os(CHILD_ENV) {
            let _session = SessionGuard::begin_in(
                std::path::Path::new(&dir),
                SessionInfo {
                    plugin_id: "segv-probe".into(),
                    plugin_name: "SEGV".into(),
                    plugin_version: "0.0.0".into(),
                    git_sha: String::new(),
                    format: HostFormat::Clap,
                    host_name: "test".into(),
                },
            );
            let handle = std::thread::Builder::new()
                .name("segv-worker".into())
                .spawn(|| std::hint::black_box(nested_fault_caller(3)))
                .expect("spawn faulting worker");
            let _ = handle.join();
            unreachable!("the child thread write above must fault");
        }
        let dir = std::env::temp_dir().join(format!("moose-segv-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let status = std::process::Command::new(std::env::current_exe().expect("test exe"))
            .args([TEST_NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn child");
        assert!(!status.success(), "child must die from the fault");
        let plugin_dir = dir.join("segv-probe");
        let report = std::fs::read_dir(&plugin_dir)
            .expect("plugin dir")
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("native-crash-"))
            .map(|e| std::fs::read_to_string(e.path()).expect("read report"))
            .expect("a native-crash report was written");
        let parsed = crate::diagnostics::DiagnosticsReport::from_json(report.as_bytes())
            .expect("report parses");
        let crash = parsed.native_crash.expect("native_crash detail");
        assert_eq!(crash.exception_name, "SIGSEGV");
        assert!(crash.rva > 0);
        assert_eq!(crash.thread_name, "segv-worker");
        assert!(
            crash.stack_base > crash.stack_limit && crash.stack_limit > 0,
            "expected valid stack bounds, got limit={:#x} base={:#x}",
            crash.stack_limit,
            crash.stack_base
        );
        assert!(
            crash.rsp >= crash.stack_limit && crash.rsp < crash.stack_base,
            "expected rsp={:#x} inside [{:#x}, {:#x})",
            crash.rsp,
            crash.stack_limit,
            crash.stack_base
        );
        assert!(
            !crash.caller_rvas.is_empty(),
            "expected at least one in-module caller RVA"
        );
        assert!(crash.caller_rvas.len() <= super::MAX_CALLER_RVAS);
        let (base, end, _exec_lo, _exec_hi, _name) =
            super::query_own_module().expect("own module found");
        let max_rva = (end - base) as u64;
        for &caller_rva in &crash.caller_rvas {
            assert!(
                caller_rva > 0 && caller_rva < max_rva,
                "caller_rva {caller_rva:#x} out of module range (max {max_rva:#x})"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stack_overflow_in_our_code_captures_stack_bounds_rsp_and_caller_rvas() {
        if let Some(dir) = std::env::var_os(OVERFLOW_CHILD_ENV) {
            let _session = SessionGuard::begin_in(
                std::path::Path::new(&dir),
                SessionInfo {
                    plugin_id: "overflow-probe".into(),
                    plugin_name: "OVERFLOW".into(),
                    plugin_version: "0.0.0".into(),
                    git_sha: String::new(),
                    format: HostFormat::Clap,
                    host_name: "test".into(),
                },
            );
            let handle = std::thread::Builder::new()
                .name("stack-probe".into())
                .stack_size(128 * 1024)
                .spawn(|| std::hint::black_box(recurse_until_stack_overflow(0)))
                .expect("spawn overflowing thread");
            let _ = handle.join();
            unreachable!("stack overflow must terminate the child");
        }
        let dir =
            std::env::temp_dir().join(format!("moose-stack-overflow-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let status = std::process::Command::new(std::env::current_exe().expect("test exe"))
            .args([
                OVERFLOW_TEST_NAME,
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(OVERFLOW_CHILD_ENV, &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn child");
        assert!(!status.success(), "child must die from stack overflow");
        let plugin_dir = dir.join("overflow-probe");
        let report = std::fs::read_dir(&plugin_dir)
            .expect("plugin dir")
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("native-crash-"))
            .map(|e| std::fs::read_to_string(e.path()).expect("read report"))
            .expect("a native-crash report was written on stack overflow");
        let parsed = crate::diagnostics::DiagnosticsReport::from_json(report.as_bytes())
            .expect("report parses");
        let crash = parsed.native_crash.expect("native_crash detail");
        // Darwin can report a stack guard page fault as SIGBUS.
        let signal = i32::try_from(crash.exception_code).expect("Unix signal number");
        assert!(
            signal == libc::SIGSEGV || (cfg!(target_os = "macos") && signal == libc::SIGBUS),
            "unexpected stack overflow signal {signal}"
        );
        assert_eq!(crash.exception_name, super::plain_signal_name(signal));
        assert!(crash.rva > 0);
        assert_eq!(crash.thread_name, "stack-probe");
        assert!(
            crash.stack_base > crash.stack_limit && crash.stack_limit > 0,
            "expected valid stack bounds on overflow, got limit={:#x} base={:#x}",
            crash.stack_limit,
            crash.stack_base
        );
        assert!(crash.rsp > 0, "expected non-zero rsp on stack overflow");
        assert!(
            !crash.caller_rvas.is_empty(),
            "expected at least one in-module caller RVA on stack overflow"
        );
        let (base, end, _exec_lo, _exec_hi, _name) =
            super::query_own_module().expect("own module found");
        let max_rva = (end - base) as u64;
        for &caller_rva in &crash.caller_rvas {
            assert!(
                caller_rva > 0 && caller_rva < max_rva,
                "overflow caller_rva {caller_rva:#x} out of module range (max {max_rva:#x})"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn neighboring_threads_report_exact_stack_bounds_not_merged_vma() {
        use std::sync::{Arc, Barrier};
        const NEIGHBORS: usize = 12;

        if let Some(dir) = std::env::var_os(NEIGHBORS_CHILD_ENV) {
            let dir_path = std::path::PathBuf::from(&dir);
            let _session = SessionGuard::begin_in(
                &dir_path,
                SessionInfo {
                    plugin_id: "bounds-probe".into(),
                    plugin_name: "BOUNDS".into(),
                    plugin_version: "0.0.0".into(),
                    git_sha: String::new(),
                    format: HostFormat::Clap,
                    host_name: "test".into(),
                },
            );
            // Spawn 12 parked neighbor threads (6 before, 6 after) so glibc allocates
            // adjacent thread stacks that Linux merges into a single VMA under
            // `MADV_GUARD_INSTALL`.
            let ready = Arc::new(Barrier::new(NEIGHBORS + 1));
            let hold = Arc::new(Barrier::new(NEIGHBORS + 1));
            let mut parked = Vec::with_capacity(NEIGHBORS);

            for i in 0..6 {
                let r = Arc::clone(&ready);
                let h = Arc::clone(&hold);
                parked.push(
                    std::thread::Builder::new()
                        .name(format!("parked-{i}"))
                        .spawn(move || {
                            r.wait();
                            h.wait();
                        })
                        .expect("spawn parked thread"),
                );
            }

            let crash_ready = Arc::clone(&ready);
            let expected_path = dir_path.join("expected-bounds.txt");
            let crash_handle = std::thread::Builder::new()
                .name("bounds-worker".into())
                .spawn(move || {
                    crash_ready.wait();
                    // Query ground-truth thread stack bounds via `pthread_getattr_np`
                    // before crashing (outside signal context).
                    // SAFETY: `pthread_getattr_np` / `pthread_attr_getstack` / `destroy` are
                    // standard POSIX/glibc calls on the live current thread with valid out pointers.
                    let (expected_limit, expected_base) = unsafe {
                        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
                        assert_eq!(
                            libc::pthread_getattr_np(libc::pthread_self(), &raw mut attr),
                            0
                        );
                        let mut addr: *mut libc::c_void = std::ptr::null_mut();
                        let mut size: libc::size_t = 0;
                        assert_eq!(
                            libc::pthread_attr_getstack(
                                &raw const attr,
                                &raw mut addr,
                                &raw mut size
                            ),
                            0
                        );
                        let _ = libc::pthread_attr_destroy(&raw mut attr);
                        let lo = addr as usize;
                        (lo, lo + size)
                    };
                    std::fs::write(
                        &expected_path,
                        format!("{expected_limit} {expected_base}\n"),
                    )
                    .expect("write expected bounds");
                    std::hint::black_box(nested_fault_caller(3))
                })
                .expect("spawn crashing worker");

            for i in 6..NEIGHBORS {
                let r = Arc::clone(&ready);
                let h = Arc::clone(&hold);
                parked.push(
                    std::thread::Builder::new()
                        .name(format!("parked-{i}"))
                        .spawn(move || {
                            r.wait();
                            h.wait();
                        })
                        .expect("spawn parked thread"),
                );
            }

            let _ = crash_handle.join();
            hold.wait();
            unreachable!("the crashing thread must terminate the child");
        }

        let dir =
            std::env::temp_dir().join(format!("moose-neighbor-bounds-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let status = std::process::Command::new(std::env::current_exe().expect("test exe"))
            .args([
                NEIGHBORS_TEST_NAME,
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(NEIGHBORS_CHILD_ENV, &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn child");
        assert!(!status.success(), "child must die from the fault");

        let expected_raw =
            std::fs::read_to_string(dir.join("expected-bounds.txt")).expect("read expected bounds");
        let mut parts = expected_raw.split_whitespace();
        let expected_limit: u64 = parts
            .next()
            .expect("expected_limit")
            .parse()
            .expect("parse expected_limit");
        let expected_base: u64 = parts
            .next()
            .expect("expected_base")
            .parse()
            .expect("parse expected_base");

        let plugin_dir = dir.join("bounds-probe");
        let report = std::fs::read_dir(&plugin_dir)
            .expect("plugin dir")
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("native-crash-"))
            .map(|e| std::fs::read_to_string(e.path()).expect("read report"))
            .expect("a native-crash report was written");
        let parsed = crate::diagnostics::DiagnosticsReport::from_json(report.as_bytes())
            .expect("report parses");
        let crash = parsed.native_crash.expect("native_crash detail");
        assert_eq!(crash.exception_name, "SIGSEGV");
        assert_eq!(crash.thread_name, "bounds-worker");
        assert_eq!(
            (crash.stack_limit, crash.stack_base),
            (expected_limit, expected_base),
            "crash stack bounds must match exact pthread_getattr_np bounds (span={} KiB), not merged VMA (got span={} KiB)",
            (expected_base - expected_limit) / 1024,
            crash.stack_base.saturating_sub(crash.stack_limit) / 1024,
        );
        assert_ne!(crash.caller_rvas, [] as [u64; 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_proc_maps_vma_line_extracts_bounds_and_permissions() {
        assert_eq!(
            super::parse_proc_maps_vma_line(
                b"7ffca4000000-7ffca4021000 rw-p 00000000 00:00 0                          [stack]"
            ),
            Some((0x7ffc_a400_0000, 0x7ffc_a402_1000, true, true))
        );
        assert_eq!(
            super::parse_proc_maps_vma_line(b"7f0000000000-7f0000001000 ---p 00000000 00:00 0"),
            Some((0x7f00_0000_0000, 0x7f00_0000_1000, false, false))
        );
        assert_eq!(super::parse_proc_maps_vma_line(b"malformed"), None);
        assert_eq!(super::parse_proc_maps_vma_line(b"2000-1000 rw-p"), None);
    }

    #[test]
    fn own_module_range_contains_this_code() {
        let (base, end, exec_lo, exec_hi, _name) =
            super::query_own_module().expect("own module found");
        let here = super::self_module_anchor as *const () as usize;
        assert!(super::address_in_module_range(here, base, end));
        assert!(super::address_in_module_range(here, exec_lo, exec_hi));
        assert!(!super::address_in_module_range(end, base, end));
    }

    #[test]
    fn installed_signals_include_sigabrt_and_exclude_sigtrap() {
        assert!(super::SIGNALS.contains(&libc::SIGABRT));
        assert!(!super::SIGNALS.contains(&libc::SIGTRAP));
        assert_eq!(super::plain_signal_name(libc::SIGABRT), "SIGABRT");
    }

    const SIGABRT_CHILD_ENV: &str = "MOOSE_UNIX_CRASH_TEST_SIGABRT_CHILD_DIR";
    const SIGABRT_TEST_NAME: &str =
        "diagnostics::veh::unix_impl::tests::sigabrt_writes_native_crash_report_with_caller_rvas";

    #[inline(never)]
    fn trigger_sigabrt_inside_module() -> ! {
        // SAFETY: Intentional abort in an isolated child test subprocess to prove our
        // SIGABRT handler captures in-module caller RVAs and chains cleanly.
        unsafe { libc::abort() }
    }

    #[test]
    #[cfg_attr(miri, ignore = "spawns subprocess and triggers real SIGABRT")]
    fn sigabrt_writes_native_crash_report_with_caller_rvas() {
        if let Ok(dir) = std::env::var(SIGABRT_CHILD_ENV) {
            let root = std::path::PathBuf::from(dir);
            let info = crate::diagnostics::SessionInfo {
                plugin_id: "sigabrt-probe".to_owned(),
                plugin_name: "SigabrtProbe".to_owned(),
                plugin_version: "1.0.0".to_owned(),
                git_sha: "deadbeef".to_owned(),
                format: crate::HostFormat::Clap,
                host_name: "TestHost".to_owned(),
            };
            let _guard = crate::diagnostics::SessionGuard::begin_in(&root, info);
            let _call = crate::diagnostics::enter_host_callback_probe();
            trigger_sigabrt_inside_module();
        }

        let dir = std::env::temp_dir().join(format!("moose-sigabrt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let status = std::process::Command::new(std::env::current_exe().expect("test exe"))
            .args([
                SIGABRT_TEST_NAME,
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SIGABRT_CHILD_ENV, &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn child");
        assert!(!status.success(), "child must terminate on SIGABRT");

        let plugin_dir = dir.join("sigabrt-probe");
        let report = std::fs::read_dir(&plugin_dir)
            .expect("plugin dir")
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("native-crash-"))
            .map(|e| std::fs::read_to_string(e.path()).expect("read report"))
            .expect("SIGABRT must write a native-crash report");
        let parsed = crate::diagnostics::DiagnosticsReport::from_json(report.as_bytes())
            .expect("report parses");
        let crash = parsed.native_crash.expect("native_crash detail");
        assert_eq!(crash.exception_name, "SIGABRT");
        assert!(
            !crash.caller_rvas.is_empty(),
            "SIGABRT report must capture in-module caller_rvas"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const FOREIGN_CHILD_ENV: &str = "MOOSE_UNIX_CRASH_TEST_FOREIGN_CHILD_DIR";
    const FOREIGN_TEST_NAME: &str =
        "diagnostics::veh::unix_impl::tests::a_fault_in_foreign_code_is_reported_if_it_kills";

    #[test]
    #[cfg_attr(miri, ignore = "spawns subprocesses that die from signals")]
    fn a_fault_in_foreign_code_is_reported_if_it_kills() {
        use std::os::unix::process::ExitStatusExt as _;

        if let Ok(dir) = std::env::var(FOREIGN_CHILD_ENV) {
            let (case, dir) = dir.split_once(':').expect("case:dir");
            let info = crate::diagnostics::SessionInfo {
                plugin_id: "foreign-probe".to_owned(),
                plugin_name: "ForeignProbe".to_owned(),
                plugin_version: "1.0.0".to_owned(),
                git_sha: "deadbeef".to_owned(),
                format: crate::HostFormat::Clap,
                host_name: "TestHost".to_owned(),
            };
            let _guard =
                crate::diagnostics::SessionGuard::begin_in(std::path::Path::new(dir), info);
            let _call = crate::diagnostics::enter_host_callback_probe();
            if case == "raise" {
                // SAFETY: an intentional signal in a child process.
                unsafe { libc::raise(libc::SIGFPE) };
            } else {
                let bad = std::hint::black_box(8_usize as *const libc::c_char);
                // SAFETY: an intentional fault inside libc, in a child process.
                std::hint::black_box(unsafe { libc::strlen(bad) });
            }
            std::process::exit(0);
        }

        for (case, signal) in [("raise", libc::SIGFPE), ("fault", libc::SIGSEGV)] {
            let dir = std::env::temp_dir()
                .join(format!("moose-foreign-test-{case}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            let status = std::process::Command::new(std::env::current_exe().expect("test exe"))
                .args([FOREIGN_TEST_NAME, "--exact", "--test-threads=1"])
                .env(FOREIGN_CHILD_ENV, format!("{case}:{}", dir.display()))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn child");
            assert_eq!(
                status.signal(),
                Some(signal),
                "{case}: same death as without us"
            );

            let saved: Vec<_> = std::fs::read_dir(dir.join("foreign-probe"))
                .expect("plugin dir")
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|ext| ext == super::CANDIDATE_EXTENSION)
                })
                .collect();
            assert_eq!(saved.len(), 1, "{case}: saved as a candidate first");
            let pending = crate::diagnostics::take_pending_crash_reports_in(&dir, "foreign-probe");
            let crash = pending
                .iter()
                .find_map(|item| item.report.native_crash.as_ref())
                .expect("a native crash report");
            assert_eq!(
                crash.exception_name,
                format!("{} (outside the plugin)", super::plain_signal_name(signal)),
            );
            assert!(!crash.caller_rvas.is_empty(), "{case}: names our caller");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
