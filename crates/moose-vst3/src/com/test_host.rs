//! Shared VST3 COM mock host implementations used across `daw_conformance_tests`,
//! `native_tests`, and `hostile_tests`.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use vst3::Steinberg::Vst::{
    Event, IComponentHandler, IComponentHandler2, IComponentHandler2Trait, IComponentHandlerTrait,
    IEventList, IEventListTrait, IHostApplication, IHostApplicationTrait, IParamValueQueue,
    IParamValueQueueTrait, IParameterChanges, IParameterChangesTrait, ParamID, ParamValue,
    String128,
};
use vst3::Steinberg::{
    FIDString, FUnknown, IBStream, IBStreamTrait, TBool, TUID, int32, int64, kInvalidArgument,
    kNotImplemented, kResultFalse, kResultOk, tresult,
};
use vst3::{Class, ComWrapper};

use super::utf16_into;

// ---------------------------------------------------------------------------
// IHostApplication
// ---------------------------------------------------------------------------

/// Mock `IHostApplication` reporting a fixed host name.
pub(crate) struct HostApp(pub(crate) &'static str);

impl HostApp {
    pub(crate) fn new(name: &'static str) -> ComWrapper<Self> {
        ComWrapper::new(Self(name))
    }

    pub(crate) fn as_context(app: &ComWrapper<Self>) -> *mut FUnknown {
        app.as_com_ref::<FUnknown>().unwrap().as_ptr()
    }
}

impl Class for HostApp {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApp {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        // SAFETY: `name` is the caller's writable `String128` out-buffer.
        if let Some(dst) = unsafe { name.as_mut() } {
            utf16_into(dst, self.0);
            kResultOk
        } else {
            kInvalidArgument
        }
    }

    unsafe fn createInstance(
        &self,
        _cid: *mut TUID,
        _iid: *mut TUID,
        _obj: *mut *mut c_void,
    ) -> tresult {
        kNotImplemented
    }
}

// ---------------------------------------------------------------------------
// IBStream
// ---------------------------------------------------------------------------

/// In-memory `IBStream` supporting `read`, `write`, and `tell`.
pub(crate) struct MemStream {
    pub(crate) data: Mutex<Vec<u8>>,
    pub(crate) pos: Mutex<usize>,
}

impl MemStream {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            data: Mutex::new(bytes),
            pos: Mutex::new(0),
        }
    }

    pub(crate) fn empty() -> ComWrapper<Self> {
        ComWrapper::new(Self::new(Vec::new()))
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.data.lock().unwrap().clone()
    }

    pub(crate) fn as_raw(stream: &ComWrapper<Self>) -> *mut IBStream {
        stream.as_com_ref::<IBStream>().unwrap().as_ptr()
    }
}

impl Class for MemStream {
    type Interfaces = (IBStream,);
}

impl IBStreamTrait for MemStream {
    unsafe fn read(&self, buffer: *mut c_void, num_bytes: int32, num_read: *mut int32) -> tresult {
        if buffer.is_null() || num_bytes < 0 {
            return kInvalidArgument;
        }
        let data = self.data.lock().unwrap();
        let mut pos = self.pos.lock().unwrap();
        let avail = data.len().saturating_sub(*pos);
        let n = (num_bytes as usize).min(avail);
        if n > 0 {
            // SAFETY: `buffer` is non-null and holds at least `num_bytes >= n` bytes. The source
            // has `n` bytes left after `pos`, and a host buffer cannot overlap our `Vec`.
            unsafe {
                std::ptr::copy_nonoverlapping(data[*pos..].as_ptr(), buffer.cast::<u8>(), n);
            }
            *pos += n;
        }
        if !num_read.is_null() {
            // SAFETY: `num_read` is non-null (checked above) and writable per `IBStream::read`.
            unsafe { *num_read = n as int32 };
        }
        kResultOk
    }

    unsafe fn write(
        &self,
        buffer: *mut c_void,
        num_bytes: int32,
        num_written: *mut int32,
    ) -> tresult {
        if buffer.is_null() || num_bytes < 0 {
            return kInvalidArgument;
        }
        let n = num_bytes as usize;
        // SAFETY: `buffer` is non-null and holds `num_bytes` readable bytes per `IBStream::write`.
        let slice = unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), n) };
        self.data.lock().unwrap().extend_from_slice(slice);
        if !num_written.is_null() {
            // SAFETY: `num_written` is non-null (checked above) and writable per `IBStream::write`.
            unsafe { *num_written = n as int32 };
        }
        kResultOk
    }

    unsafe fn seek(&self, _pos: int64, _mode: int32, _result: *mut int64) -> tresult {
        kNotImplemented
    }

    unsafe fn tell(&self, result: *mut int64) -> tresult {
        if !result.is_null() {
            // SAFETY: `result` is non-null (checked above) and writable per `IBStream::tell`.
            unsafe { *result = *self.pos.lock().unwrap() as int64 };
        }
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// IEventList
// ---------------------------------------------------------------------------

/// Mock `IEventList` that serves `input` events and optionally captures output
/// events passed to `addEvent`.
pub(crate) struct TestEventList {
    input: Vec<Event>,
    accept_add: bool,
    added: Mutex<Vec<Event>>,
    last_read: AtomicI32,
}

impl TestEventList {
    /// Read-only host input event list (`addEvent` returns `kResultFalse`).
    pub(crate) fn input(events: Vec<Event>) -> ComWrapper<Self> {
        ComWrapper::new(Self {
            input: events,
            accept_add: false,
            added: Mutex::new(Vec::new()),
            last_read: AtomicI32::new(-1),
        })
    }

    /// Output event list that records every event passed to `addEvent`.
    pub(crate) fn recording() -> ComWrapper<Self> {
        ComWrapper::new(Self {
            input: Vec::new(),
            accept_add: true,
            added: Mutex::new(Vec::new()),
            last_read: AtomicI32::new(-1),
        })
    }

    pub(crate) fn added(&self) -> Vec<Event> {
        self.added.lock().unwrap().clone()
    }

    pub(crate) fn last_read(&self) -> i32 {
        self.last_read.load(Ordering::Relaxed)
    }

    pub(crate) fn as_raw(list: &ComWrapper<Self>) -> *mut IEventList {
        list.as_com_ref::<IEventList>().unwrap().as_ptr()
    }
}

impl Class for TestEventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for TestEventList {
    unsafe fn getEventCount(&self) -> int32 {
        self.input.len() as int32
    }

    unsafe fn getEvent(&self, index: int32, out: *mut Event) -> tresult {
        self.last_read.store(index, Ordering::Relaxed);
        match self.input.get(index as usize) {
            Some(ev) if !out.is_null() => {
                // SAFETY: `out` is non-null and writable per `IEventList::getEvent`.
                unsafe { out.write(*ev) };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn addEvent(&self, event: *mut Event) -> tresult {
        if !self.accept_add || event.is_null() {
            return kResultFalse;
        }
        // SAFETY: `event` is non-null and readable per `IEventList::addEvent`.
        let ev = unsafe { *event };
        self.added.lock().unwrap().push(ev);
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// IParamValueQueue / IParameterChanges
// ---------------------------------------------------------------------------

/// Mock `IParamValueQueue` serving input points and recording output points.
pub(crate) struct ParamQueue {
    pub(crate) id: u32,
    pub(crate) points: Vec<(i32, f64)>,
    pub(crate) added: Mutex<Vec<(i32, f64)>>,
}

impl Class for ParamQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParamQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id
    }

    unsafe fn getPointCount(&self) -> int32 {
        self.points.len() as int32
    }

    unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
        let Some(&(o, v)) = self.points.get(index as usize) else {
            return kResultFalse;
        };
        // SAFETY: The component passes writable `offset` and `value` out-slots.
        unsafe {
            offset.write(o);
            value.write(v);
        }
        kResultOk
    }

    unsafe fn addPoint(&self, offset: int32, value: ParamValue, index: *mut int32) -> tresult {
        let mut added = self.added.lock().unwrap();
        added.push((offset, value));
        // SAFETY: The component passes a writable `index` out-slot.
        unsafe { index.write(added.len() as int32 - 1) };
        kResultOk
    }
}

/// Mock `IParameterChanges` for both input queues and growable output queues.
pub(crate) struct ParamChanges(pub(crate) Mutex<Vec<ComWrapper<ParamQueue>>>);

impl ParamChanges {
    pub(crate) fn from_queues(queues: &[(u32, &[(i32, f64)])]) -> ComWrapper<Self> {
        ComWrapper::new(Self(Mutex::new(
            queues
                .iter()
                .map(|&(id, points)| {
                    ComWrapper::new(ParamQueue {
                        id,
                        points: points.to_vec(),
                        added: Mutex::new(Vec::new()),
                    })
                })
                .collect(),
        )))
    }

    pub(crate) fn as_raw(changes: &ComWrapper<Self>) -> *mut IParameterChanges {
        changes.as_com_ref::<IParameterChanges>().unwrap().as_ptr()
    }
}

impl Class for ParamChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParamChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.0.lock().unwrap().len() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        self.0
            .lock()
            .unwrap()
            .get(index as usize)
            .and_then(ComWrapper::as_com_ref::<IParamValueQueue>)
            .map_or(std::ptr::null_mut(), |q| q.as_ptr())
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        let mut queues = self.0.lock().unwrap();
        // SAFETY: The component passes a readable `id` and a writable `index`.
        let id = unsafe { *id };
        let at = queues.iter().position(|q| q.id == id).unwrap_or_else(|| {
            queues.push(ComWrapper::new(ParamQueue {
                id,
                points: Vec::new(),
                added: Mutex::new(Vec::new()),
            }));
            queues.len() - 1
        });
        // SAFETY: `index` is a writable out-slot per `addParameterData`.
        unsafe { index.write(at as int32) };
        queues[at]
            .as_com_ref::<IParamValueQueue>()
            .map_or(std::ptr::null_mut(), |q| q.as_ptr())
    }
}

// ---------------------------------------------------------------------------
// IComponentHandler / IComponentHandler2
// ---------------------------------------------------------------------------

/// Minimal no-op `IComponentHandler` returning `kResultOk` for every callback.
pub(crate) struct NoopHandler;

impl NoopHandler {
    pub(crate) fn new() -> ComWrapper<Self> {
        ComWrapper::new(Self)
    }

    pub(crate) fn as_raw(handler: &ComWrapper<Self>) -> *mut IComponentHandler {
        handler.as_com_ref::<IComponentHandler>().unwrap().as_ptr()
    }
}

impl Class for NoopHandler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for NoopHandler {
    unsafe fn beginEdit(&self, _: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn performEdit(&self, _: ParamID, _: ParamValue) -> tresult {
        kResultOk
    }
    unsafe fn endEdit(&self, _: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn restartComponent(&self, _: int32) -> tresult {
        kResultOk
    }
}

/// Recording `IComponentHandler` + `IComponentHandler2` logging every edit,
/// restart, group edit, and dirty call.
#[derive(Default)]
pub(crate) struct RecordingHandler {
    entries: Mutex<Vec<String>>,
    dirty_calls: AtomicUsize,
}

impl RecordingHandler {
    pub(crate) fn new() -> ComWrapper<Self> {
        ComWrapper::new(Self::default())
    }

    pub(crate) fn as_raw(handler: &ComWrapper<Self>) -> *mut IComponentHandler {
        handler.as_com_ref::<IComponentHandler>().unwrap().as_ptr()
    }

    pub(crate) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.entries.lock().unwrap())
    }

    pub(crate) fn dirty_calls(&self) -> usize {
        self.dirty_calls.load(Ordering::Acquire)
    }

    fn log(&self, entry: String) -> tresult {
        self.entries.lock().unwrap().push(entry);
        kResultOk
    }
}

impl Class for RecordingHandler {
    type Interfaces = (IComponentHandler, IComponentHandler2);
}

impl IComponentHandlerTrait for RecordingHandler {
    unsafe fn beginEdit(&self, id: ParamID) -> tresult {
        self.log(format!("begin {id}"))
    }
    unsafe fn performEdit(&self, id: ParamID, _: ParamValue) -> tresult {
        self.log(format!("perform {id}"))
    }
    unsafe fn endEdit(&self, id: ParamID) -> tresult {
        self.log(format!("end {id}"))
    }
    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        self.log(format!("restart {flags}"))
    }
}

impl IComponentHandler2Trait for RecordingHandler {
    unsafe fn setDirty(&self, state: TBool) -> tresult {
        if state != 0 {
            self.dirty_calls.fetch_add(1, Ordering::AcqRel);
        }
        self.log("dirty".into())
    }
    unsafe fn requestOpenEditor(&self, _: FIDString) -> tresult {
        kNotImplemented
    }
    unsafe fn startGroupEdit(&self) -> tresult {
        self.log("group".into())
    }
    unsafe fn finishGroupEdit(&self) -> tresult {
        self.log("group end".into())
    }
}
