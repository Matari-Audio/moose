//! Fixed-size call stacks as raw addresses, rendered as `module+0xOFFSET`.
//!
//! Shipped plugins carry no symbols, so a symbolised backtrace reads `<unknown>`. An offset into
//! a named module survives that: the archived debug file for the build turns it back into a
//! function and line. Recording the addresses allocates nothing, so a panic hook may do it on any
//! thread and leave the rendering to a host or worker thread.

use std::fmt::Write as _;

/// Frames kept per stack.
const MAX_FRAMES: usize = 64;

/// Return addresses, innermost first.
#[derive(Clone, Copy)]
pub(crate) struct RawStack {
    frames: [usize; MAX_FRAMES],
    len: usize,
}

impl RawStack {
    pub(crate) const fn empty() -> Self {
        Self {
            frames: [0; MAX_FRAMES],
            len: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// Replaces the contents with the calling thread's stack.
    pub(crate) fn capture(&mut self) {
        self.len = capture_into(&mut self.frames).min(MAX_FRAMES);
    }

    /// One `module+0xOFFSET` line per frame.
    pub(crate) fn render(&self) -> String {
        let mut out = String::new();
        for (index, &address) in self.frames[..self.len].iter().enumerate() {
            let _ = writeln!(out, "{index:>2}: {}", describe_address(address));
        }
        out
    }
}

/// `module+0xOFFSET`, or `unmapped+0xADDRESS` for code no file backs.
pub(crate) fn describe_address(address: usize) -> String {
    module_of(address).map_or_else(
        || format!("unmapped+0x{address:x}"),
        |(name, base)| format!("{name}+0x{:x}", address.wrapping_sub(base)),
    )
}

/// The file name without its folders, which may name the user.
#[cfg(all(any(windows, target_vendor = "apple", target_env = "gnu"), not(miri)))]
fn base_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

#[cfg(all(windows, not(miri)))]
fn capture_into(frames: &mut [usize; MAX_FRAMES]) -> usize {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a small fixed array length"
    )]
    // SAFETY: `frames` holds `MAX_FRAMES` pointer-sized slots, and the hash is optional.
    let count = unsafe {
        RtlCaptureStackBackTrace(
            0,
            MAX_FRAMES as u32,
            frames.as_mut_ptr().cast(),
            std::ptr::null_mut(),
        )
    };
    usize::from(count)
}

#[cfg(all(windows, not(miri)))]
fn module_of(address: usize) -> Option<(String, usize)> {
    let mut path = [0_u16; 300];
    let (len, base) = mapped_file(address, &mut path)?;
    let path = String::from_utf16_lossy(&path[..len]);
    let name = base_name(&path);
    (!name.is_empty()).then(|| (name.to_owned(), base))
}

/// The length of the path in `path` of the file mapped at `address`, and where its image starts.
///
/// Asks the kernel's memory map, never the loader: a stalled thread may hold the loader lock. It
/// does not allocate, so a crash handler may call it.
#[cfg(all(windows, not(miri)))]
pub(super) fn mapped_file(address: usize, path: &mut [u16; 300]) -> Option<(usize, usize)> {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `MEMORY_BASIC_INFORMATION` is plain data.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a query of the memory map; `address` is never dereferenced.
    let queried = unsafe {
        VirtualQuery(
            address as *const std::ffi::c_void,
            &raw mut info,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried == 0 || info.AllocationBase.is_null() {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a small fixed array length"
    )]
    // SAFETY: `path` holds the given number of units, and the base came from the query above.
    let len = unsafe {
        K32GetMappedFileNameW(
            GetCurrentProcess(),
            info.AllocationBase,
            path.as_mut_ptr(),
            path.len() as u32,
        )
    } as usize;
    (len > 0 && len <= path.len()).then_some((len, info.AllocationBase as usize))
}

#[cfg(all(any(target_vendor = "apple", target_env = "gnu"), unix, not(miri)))]
fn capture_into(frames: &mut [usize; MAX_FRAMES]) -> usize {
    // SAFETY: `frames` holds `MAX_FRAMES` pointer-sized slots.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    let count = unsafe { libc::backtrace(frames.as_mut_ptr().cast(), MAX_FRAMES as libc::c_int) };
    usize::try_from(count).unwrap_or(0)
}

#[cfg(all(any(target_vendor = "apple", target_env = "gnu"), unix, not(miri)))]
fn module_of(address: usize) -> Option<(String, usize)> {
    // SAFETY: `Dl_info` is plain data.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: looks the address up; it is never dereferenced.
    let found = unsafe { libc::dladdr(address as *const libc::c_void, &raw mut info) };
    if found == 0 || info.dli_fname.is_null() {
        return None;
    }
    // SAFETY: a successful `dladdr` returns a NUL-terminated name owned by the loaded module.
    let path = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }.to_string_lossy();
    Some((base_name(&path).to_owned(), info.dli_fbase as usize))
}

#[cfg(any(
    miri,
    not(any(windows, all(unix, any(target_vendor = "apple", target_env = "gnu"))))
))]
fn capture_into(_frames: &mut [usize; MAX_FRAMES]) -> usize {
    0
}

#[cfg(any(
    miri,
    not(any(windows, all(unix, any(target_vendor = "apple", target_env = "gnu"))))
))]
fn module_of(_address: usize) -> Option<(String, usize)> {
    None
}
