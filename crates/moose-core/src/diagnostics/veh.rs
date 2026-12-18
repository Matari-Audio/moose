//! Scoped Windows Vectored Exception Handler (VEH), exact RVA computation, and
//! zero-allocation emergency crash writer.
//!
//! Safety guarantees:
//! - On Windows, `acquire_veh` precomputes this DLL's `[module_base, module_end)` virtual
//!   address range from its PE `SizeOfImage` header on a cold lifecycle thread. Inside the
//!   VEH callback itself, we perform only a lock-free integer range check (never calling
//!   `GetModuleHandleExW` or acquiring the Windows loader lock) and immediately return
//!   `EXCEPTION_CONTINUE_SEARCH` for any exception outside our own module or any non-fatal
//!   exception (C++ EH, CLR, debugger breakpoints, `SetThreadName`). We never hijack the
//!   host DAW or peer plugins.
//! - Inside the VEH callback, zero Rust heap allocations, zero mutex locks, and zero
//!   large stack buffers are used: only raw Win32 `CreateFileW`/`WriteFile`/`FlushFileBuffers`
//!   against pre-prepared static buffers.

use super::{ReportKind, SCHEMA_VERSION};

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
    w.kv_u64(&mut first, "instance_id", meta.instance_id);
    w.kv_str(&mut first, "os", meta.os);
    w.kv_str(&mut first, "os_version", meta.os_version);
    w.kv_str(&mut first, "cpu_arch", meta.cpu_arch);
    w.kv_str(&mut first, "gpu_backend", meta.gpu_backend);
    w.kv_str(&mut first, "gpu_adapter", meta.gpu_adapter);
    w.kv_str(&mut first, "gpu_driver_version", meta.gpu_driver_version);
    w.kv_u64(&mut first, "started_at_ms", meta.started_at_ms);
    w.kv_u64(&mut first, "detected_at_ms", meta.last_milestone_at_ms);
    w.kv_str(&mut first, "last_milestone", meta.last_milestone);
    w.kv_u64(
        &mut first,
        "last_milestone_at_ms",
        meta.last_milestone_at_ms,
    );
    w.kv_u64(&mut first, "elapsed_since_milestone_ms", 0);
    w.push_bytes(b",\"breadcrumbs\":[],\"native_crash\":{");
    let mut nf = true;
    w.kv_u64(&mut nf, "exception_code", u64::from(code));
    w.kv_str(&mut nf, "exception_name", exception_name);
    w.kv_u64(&mut nf, "rva", rva);
    w.kv_u64(&mut nf, "module_base", module_base);
    w.kv_u64(&mut nf, "fault_address", fault_address);
    w.kv_str(&mut nf, "module_name", meta.module_name);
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_WRITE, HMODULE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FlushFileBuffers,
        WriteFile,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
        RemoveVectoredExceptionHandler,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };

    use super::{
        VehMetadataSnapshot, address_in_module_range, format_veh_json_into,
        is_fatal_exception_code, parse_pe_size_of_image,
    };

    const PATH_UTF16_CAP: usize = 320;
    const OUT_BUF_CAP: usize = 4096;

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
    static VEH_WRITING: AtomicBool = AtomicBool::new(false);
    static OWN_MODULE: AtomicUsize = AtomicUsize::new(0);
    static OWN_MODULE_END: AtomicUsize = AtomicUsize::new(0);

    struct VehRegistration {
        refcount: usize,
        handle: usize,
    }

    static VEH_REG: Mutex<VehRegistration> = Mutex::new(VehRegistration {
        refcount: 0,
        handle: 0,
    });

    fn self_module_anchor() {}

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
        let (own_mod, _) = query_own_module();
        if own_mod == 0 {
            return;
        }
        // SAFETY: `own_mod` is our own live loaded PE module base; reading its first 4096 bytes
        // (one mapped PE header page) on a cold lifecycle thread is always valid.
        let header_page = unsafe { std::slice::from_raw_parts(own_mod as *const u8, 4096) };
        let Some(size_of_image) = parse_pe_size_of_image(header_page) else {
            return;
        };
        let own_end = own_mod.saturating_add(size_of_image);
        OWN_MODULE.store(own_mod, Ordering::Release);
        OWN_MODULE_END.store(own_end, Ordering::Release);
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
        let cur = ACTIVE_SLOT.load(Ordering::Relaxed);
        let next = 1 - cur;
        let (_, own_name) = query_own_module();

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
        ACTIVE_SLOT.store(next, Ordering::Release);
    }

    unsafe extern "system" fn veh_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
        if info.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // SAFETY: `info` is non-null and points to the OS-provided `EXCEPTION_POINTERS`.
        let rec = unsafe { (*info).ExceptionRecord };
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
        if !is_fatal_exception_code(code) || fault_addr.is_null() {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        let own_mod = OWN_MODULE.load(Ordering::Acquire);
        let own_end = OWN_MODULE_END.load(Ordering::Acquire);
        if !address_in_module_range(fault_addr as usize, own_mod, own_end) {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        if VEH_WRITING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        let idx = ACTIVE_SLOT.load(Ordering::Acquire);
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

            // SAFETY: `VEH_WRITING` CAS succeeded, granting this thread exclusive access
            // to `VEH_OUT_BUF` for the remainder of the process.
            let out_buf = unsafe { &mut *VEH_OUT_BUF.0.get() };
            let written_len = format_veh_json_into(
                out_buf,
                &meta,
                code,
                fault_addr as usize as u64,
                own_mod as u64,
            );
            if written_len > 0 {
                // SAFETY: `slot.path_utf16` is NUL-terminated; `CreateFileW`/`WriteFile`/
                // `FlushFileBuffers`/`CloseHandle` are low-level kernel32 calls with no Rust allocs.
                unsafe {
                    let handle = CreateFileW(
                        slot.path_utf16.as_ptr(),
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
                            reason = "written_len <= OUT_BUF_CAP (4096), fits in u32"
                        )]
                        let _ = WriteFile(
                            handle,
                            out_buf.as_ptr(),
                            written_len as u32,
                            &raw mut bytes_written,
                            std::ptr::null_mut(),
                        );
                        let _ = FlushFileBuffers(handle);
                        let _ = CloseHandle(handle);
                    }
                }
            }
        }

        EXCEPTION_CONTINUE_SEARCH
    }
}

#[cfg(all(target_os = "windows", not(miri)))]
pub(crate) use win_impl::{acquire_veh, publish_veh_snapshot, release_veh};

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
