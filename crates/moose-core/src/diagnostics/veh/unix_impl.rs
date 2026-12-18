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

use super::{VehMetadataSnapshot, address_in_module_range, format_native_crash_json_into};

const PATH_CAP: usize = 512;
const OUT_BUF_CAP: usize = 4096;
const SIGNALS: [libc::c_int; 4] = [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE];

fn signal_name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGBUS => "SIGBUS",
        libc::SIGILL => "SIGILL",
        libc::SIGFPE => "SIGFPE",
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
static OUT_BUF: SyncCell<[u8; OUT_BUF_CAP]> = SyncCell(UnsafeCell::new([0; OUT_BUF_CAP]));
static WRITING: AtomicBool = AtomicBool::new(false);
static OWN_BASE: AtomicUsize = AtomicUsize::new(0);
static OWN_END: AtomicUsize = AtomicUsize::new(0);
static OWN_NAME: Mutex<FixedStr<96>> = Mutex::new(FixedStr::empty());
static REFCOUNT: Mutex<usize> = Mutex::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static OLD_ACTIONS: SyncCell<[Option<libc::sigaction>; 4]> = SyncCell(UnsafeCell::new([None; 4]));

fn self_module_anchor() {}

/// `[base, end)` of the loaded object containing this code, plus its file name.
#[cfg(not(target_vendor = "apple"))]
fn query_own_module() -> Option<(usize, usize, String)> {
    struct Search {
        anchor: usize,
        found: Option<(usize, usize, String)>,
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
        for i in 0..usize::from(info.dlpi_phnum) {
            // SAFETY: `dlpi_phdr` points to `dlpi_phnum` program headers.
            let ph = unsafe { &*info.dlpi_phdr.add(i) };
            if ph.p_type == libc::PT_LOAD {
                let start = bias.wrapping_add(ph.p_vaddr as usize);
                lo = lo.min(start);
                hi = hi.max(start.wrapping_add(ph.p_memsz as usize));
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
            search.found = Some((lo, hi, name));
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

/// `[base, end)` of the loaded Mach-O image containing this code, plus its file name.
#[cfg(target_vendor = "apple")]
fn query_own_module() -> Option<(usize, usize, String)> {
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
        let name = if info.dli_fname.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(info.dli_fname)
                .to_string_lossy()
                .into_owned()
        };
        Some((base, end, name))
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
    let Some((base, end, path)) = query_own_module() else {
        return;
    };
    OWN_BASE.store(base, Ordering::Release);
    OWN_END.store(end, Ordering::Release);
    let base_name = path.rsplit('/').next().unwrap_or(&path).to_owned();
    OWN_NAME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set(&base_name);
    // The handler stays installed for the life of the process; keep its code mapped.
    crate::tasks::pin_module_for_shared_workers();

    // SAFETY: `sigaction` is the documented way to install a handler; `OLD_ACTIONS` is only
    // written here, under `SLOT_WRITER_LOCK`, before `INSTALLED` publishes it.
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
            let _ = libc::sigaction(sig, &raw const act, std::ptr::null_mut());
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
        let cur = ACTIVE_SLOT.load(Ordering::Relaxed);
        let next = 1 - cur;
        // SAFETY: writers are serialized and `next` is not the published slot.
        unsafe {
            *SLOTS[next].0.get() = Slot::empty();
        }
        ACTIVE_SLOT.store(next, Ordering::Release);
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
    let next = 1 - ACTIVE_SLOT.load(Ordering::Relaxed);
    // SAFETY: writers are serialized and `next` is not the published slot.
    unsafe {
        *SLOTS[next].0.get() = slot;
    }
    ACTIVE_SLOT.store(next, Ordering::Release);
}

/// Program counter at the fault, read from the signal's `ucontext_t`.
///
/// # Safety
/// `uc` must be the third argument the kernel passed to an `SA_SIGINFO` handler.
#[allow(
    unused_variables,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
unsafe fn fault_pc(uc: *mut libc::c_void) -> usize {
    if uc.is_null() {
        return 0;
    }
    let uc = uc.cast::<libc::ucontext_t>();
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // SAFETY: per the function contract.
        return unsafe { (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize };
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        // SAFETY: per the function contract.
        return unsafe { (*uc).uc_mcontext.pc as usize };
    }
    #[cfg(all(target_vendor = "apple", target_arch = "x86_64"))]
    {
        // SAFETY: per the function contract; `uc_mcontext` points at the saved thread state.
        return unsafe { (*(*uc).uc_mcontext).__ss.__rip as usize };
    }
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    {
        // SAFETY: per the function contract; `uc_mcontext` points at the saved thread state.
        return unsafe { (*(*uc).uc_mcontext).__ss.__pc as usize };
    }
    #[allow(unreachable_code)]
    0
}

extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid `ucontext_t` to `SA_SIGINFO` handlers.
    let pc = unsafe { fault_pc(uc) };
    let base = OWN_BASE.load(Ordering::Acquire);
    let end = OWN_END.load(Ordering::Acquire);
    let ours = address_in_module_range(pc, base, end);
    if ours
        && WRITING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        write_report(sig, pc, base);
    }
    // SAFETY: `info`/`uc` are forwarded unchanged to the previous handler.
    unsafe { chain(sig, info, uc, ours) };
}

fn write_report(sig: libc::c_int, pc: usize, base: usize) {
    let idx = ACTIVE_SLOT.load(Ordering::Acquire);
    // SAFETY: `idx` is 0 or 1 and the published slot is never written while active.
    let slot = unsafe { &*SLOTS[idx].0.get() };
    if !slot.ready || slot.path[0] == 0 {
        return;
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
    // SAFETY: the `WRITING` CAS gives this thread sole access to `OUT_BUF`.
    let out = unsafe { &mut *OUT_BUF.0.get() };
    #[allow(clippy::cast_sign_loss)]
    let len = format_native_crash_json_into(
        out,
        &meta,
        sig as u32,
        signal_name(sig),
        pc as u64,
        base as u64,
    );
    if len == 0 {
        return;
    }
    // SAFETY: `slot.path` is NUL-terminated (it is shorter than `PATH_CAP`); `open`, `write`
    // and `close` are async-signal-safe.
    unsafe {
        let fd = libc::open(
            slot.path.as_ptr().cast(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        );
        if fd < 0 {
            return;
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
    }
}

/// Hands the signal to whatever was installed before us.
///
/// # Safety
/// Must only be called from [`handler`] with its own arguments.
unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, uc: *mut libc::c_void, ours: bool) {
    let Some(i) = SIGNALS.iter().position(|&s| s == sig) else {
        return;
    };
    // SAFETY: `OLD_ACTIONS` is immutable once `INSTALLED` is set (before this handler exists).
    let Some(old) = (unsafe { (*OLD_ACTIONS.0.get())[i] }) else {
        return;
    };
    let target = old.sa_sigaction;
    if target == libc::SIG_DFL || target == libc::SIG_IGN {
        // Restore the default action and return: the faulting instruction re-executes and
        // the kernel terminates the process as it would have without us.
        let _ = ours;
        // SAFETY: plain `sigaction` reset; async-signal-safe.
        unsafe {
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&raw mut dfl.sa_mask);
            let _ = libc::sigaction(sig, &raw const dfl, std::ptr::null_mut());
        }
        return;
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
            // SAFETY: deliberately faults so the handler under test runs.
            unsafe { std::ptr::null_mut::<u8>().write_volatile(1) };
            unreachable!("the write above must fault");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn own_module_range_contains_this_code() {
        let (base, end, _name) = super::query_own_module().expect("own module found");
        let here = super::self_module_anchor as *const () as usize;
        assert!(super::address_in_module_range(here, base, end));
        assert!(!super::address_in_module_range(end, base, end));
    }
}
