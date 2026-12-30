/// AU v3 Swift implementation - delegates all plugin logic to the Rust
/// framework via C FFI (g_callbacks function pointer table).
import os.log
import AudioToolbox
import CoreMIDI
import Darwin

private typealias MooseAuParamSnapshotBeginFn = @convention(c) (UnsafeMutableRawPointer?) -> Void
private typealias MooseAuParamSnapshotEndFn = @convention(c) () -> Void
private typealias MooseAuResetCheckedFn = @convention(c) (UnsafeMutableRawPointer?, Double, UInt32) -> Int32

/// Execute `body` with a non-retaining handle to the framework image that
/// supplies `anchor` (a function pointer in `AuCallbacks`).
private func withPluginImageHandle<T>(
    _ anchor: UnsafeRawPointer,
    _ body: (UnsafeMutableRawPointer) -> T?
) -> T? {
    var image = Dl_info()
    guard dladdr(anchor, &image) != 0,
          let path = image.dli_fname,
          let handle = dlopen(path, RTLD_LAZY | RTLD_NOLOAD | RTLD_FIRST) else {
        return nil
    }
    defer { dlclose(handle) }
    return body(handle)
}

/// Resolve the optional v14 pair from the image that supplies the catalog
/// callbacks. The table itself is heap allocated, so use a function address.
private func mooseAuParamSnapshotFunctions(
    _ callbacks: UnsafePointer<AuCallbacks>
) -> (MooseAuParamSnapshotBeginFn, MooseAuParamSnapshotEndFn)? {
    guard let paramCount = callbacks.pointee.param_count else { return nil }
    return withPluginImageHandle(unsafeBitCast(paramCount, to: UnsafeRawPointer.self)) { handle in
        // The framework is already linked by the extension. Allow older v14
        // frameworks that do not export the snapshot pair.
        guard let begin = dlsym(handle, "moose_au_param_snapshot_begin"),
              let end = dlsym(handle, "moose_au_param_snapshot_end") else {
            return nil
        }
        return (
            unsafeBitCast(begin, to: MooseAuParamSnapshotBeginFn.self),
            unsafeBitCast(end, to: MooseAuParamSnapshotEndFn.self)
        )
    }
}

/// Resolve the optional additive checked prepare/reset helper from the
/// framework image, preserving binary compatibility with older v15 frameworks.
private func mooseAuResetCheckedFunction(
    _ callbacks: UnsafePointer<AuCallbacks>
) -> MooseAuResetCheckedFn? {
    guard let resetFn = callbacks.pointee.reset else { return nil }
    return withPluginImageHandle(unsafeBitCast(resetFn, to: UnsafeRawPointer.self)) { handle in
        guard let sym = dlsym(handle, "moose_au_reset_checked") else { return nil }
        return unsafeBitCast(sym, to: MooseAuResetCheckedFn.self)
    }
}

private let logger = Logger(subsystem: "com.moose.au3", category: "AUExt")
import AVFAudio
import CoreAudioKit

#if os(iOS)
import UIKit
// AppKit `NSView` / `NSSize` / `NSRect` are macOS-only. The iOS
// AUv3 view-controller hosts a UIView; the helpers below alias
// the AppKit types to their UIKit equivalents so most of the
// factory code stays platform-agnostic.
typealias NSView = UIView
typealias NSSize = CGSize
typealias NSRect = CGRect
#else
import AppKit
#endif

// MARK: - UMP helpers

/// `AURenderEventMIDISysEx` / `AURenderEventMIDIEventList` raw values from
/// `AudioToolbox/AudioUnitProperties.h`. Compare the imported event's raw
/// discriminator so the code does not depend on Swift overlay case spelling.
let kAURenderEventMIDISysExRaw: UInt8 = 9
let kAURenderEventMIDIEventListRaw: UInt8 = 10
private let auMIDIDataOffset = MemoryLayout<AUMIDIEvent>.offset(of: \AUMIDIEvent.data)!
private let auMIDIEventListOffset =
    MemoryLayout<AUMIDIEventList>.offset(of: \AUMIDIEventList.eventList)!
private let midiEventListPacketOffset =
    MemoryLayout<MIDIEventList>.offset(of: \MIDIEventList.packet)!
private let midiEventPacketWordsOffset =
    MemoryLayout<MIDIEventPacket>.offset(of: \MIDIEventPacket.words)!

/// The ABI tail version the plugin binary declares, or 0 when the
/// version word lacks its 'MAu\0' magic tag. Checking the magic prevents
/// cross-binary skew between older plugin frameworks and newer appexes
/// (or vice versa) before any struct field past offset 0 is read.
func mooseAbiTailVersion(_ cb: UnsafePointer<AuCallbacks>) -> UInt32 {
    let word = cb.pointee.abi_version
    guard word & MOOSE_AU_ABI_MAGIC_MASK == MOOSE_AU_ABI_MAGIC else { return 0 }
    return word & 0xFF
}

/// UMP packet length in 32-bit words by message type. Spec: MIDI
/// 2.0 M2-104-UM, §2.1.4 (Message Type field).
@inline(__always) func umpPacketLength(messageType mt: UInt8) -> Int {
    switch mt & 0xF {
    case 0x0, 0x1, 0x2, 0x6, 0x7: return 1
    case 0x3, 0x4, 0x8, 0x9, 0xA: return 2
    case 0xB, 0xC: return 3
    default: return 4
    }
}

@inline(__always) func umpProtocolAccepts(_ protocolID: UInt8, _ messageType: UInt8) -> Bool {
    switch messageType & 0xF {
    case 0x2: return protocolID == 1
    case 0x4: return protocolID == 2
    default: return protocolID == 1 || protocolID == 2
    }
}

/// Convert an `AURenderEvent` timestamp into a slice-relative frame offset.
/// Per `AudioToolbox/AUAudioUnit.h`, the base `AUAudioUnit` implementation
/// translates `AUEventSampleTimeImmediate` to a true `AUEventSampleTime`
/// before calling `internalRenderBlock`, so subclasses never observe the
/// immediate sentinel and invalid negative timestamps are rejected strictly.
@inline(__always) func sampleOffset(
    _ eventTime: AUEventSampleTime, _ bufferStart: Int64, _ frameCount: UInt32
) -> UInt32? {
    let (relative, overflow) = eventTime.subtractingReportingOverflow(bufferStart)
    guard !overflow, relative >= 0, relative < Int64(frameCount) else { return nil }
    return UInt32(relative)
}

/// Forward every UMP in Apple's native `AUMIDIEventList` layout without
/// decoding or changing its protocol, cable, words, or packet width.
func forwardMIDIEventList(
    event: UnsafePointer<AURenderEvent>,
    bufStart: Int64,
    frameCount: UInt32,
    nativeBuf: UnsafeMutablePointer<AuNativeEvent>,
    nativeCount: inout UInt32,
    overflow: inout UInt32
) -> Bool {
    let native = UnsafeRawPointer(event).assumingMemoryBound(to: AUMIDIEventList.self)
    let list = UnsafeRawPointer(native).advanced(by: auMIDIEventListOffset)
        .assumingMemoryBound(to: MIDIEventList.self)
    let rawProtocol = list.pointee.protocol.rawValue
    guard rawProtocol == 1 || rawProtocol == 2 else { return false }
    let protocolID = UInt8(rawProtocol)
    var packet = UnsafeRawPointer(list).advanced(by: midiEventListPacketOffset)
        .assumingMemoryBound(to: MIDIEventPacket.self)
    let numPackets = list.pointee.numPackets
    let eventTime = native.pointee.eventSampleTime
    var packetIdx: UInt32 = 0
    while packetIdx < numPackets {
        let wordCount = packet.pointee.wordCount
        guard wordCount > 0,
              let packetOffset = Int64(exactly: packet.pointee.timeStamp) else {
            return false
        }
        let (packetTime, timeOverflow) = eventTime.addingReportingOverflow(packetOffset)
        guard !timeOverflow,
              let offset = sampleOffset(packetTime, bufStart, frameCount) else { return false }
        let words = UnsafeRawPointer(packet).advanced(by: midiEventPacketWordsOffset)
            .assumingMemoryBound(to: UInt32.self)
        var i: UInt32 = 0
        while i < wordCount {
            let w0 = words[Int(i)]
            let mt = UInt8((w0 >> 28) & 0xF)
            let packetWords = UInt32(umpPacketLength(messageType: mt))
            if packetWords > wordCount - i { return false }
            if nativeCount < 256 {
                var out = AuNativeEvent()
                out.sample_offset = offset
                out.port = UInt16(native.pointee.cable)
                out.kind = UInt8(AU_NATIVE_EVENT_UMP)
                out.protocol = protocolID
                out.data_len = packetWords
                out.words = (
                    w0,
                    packetWords > 1 ? words[Int(i + 1)] : 0,
                    packetWords > 2 ? words[Int(i + 2)] : 0,
                    packetWords > 3 ? words[Int(i + 3)] : 0)
                nativeBuf[Int(nativeCount)] = out
                nativeCount += 1
            } else {
                overflow = 1
            }
            i += packetWords
        }
        packet = UnsafePointer(MIDIEventPacketNext(packet))
        packetIdx += 1
    }
    return true
}

// A deinterleaved float32 format for `channels`. `standardFormat` only
// defines mono/stereo layouts and returns nil for wider counts, so a
// surround bus (declared via a multi-entry `bus_layouts()`) needs an
// explicit channel layout or the force-unwrap would trap at init and the
// host would see the appex fail to open (OpenAComponent 4097).
func mooseAudioFormat(sampleRate: Double, channels: AVAudioChannelCount) -> AVAudioFormat? {
    if channels <= 2 {
        return AVAudioFormat(standardFormatWithSampleRate: sampleRate, channels: channels)
    }
    let tag: AudioChannelLayoutTag
    switch channels {
    case 3: tag = kAudioChannelLayoutTag_MPEG_3_0_A
    case 4: tag = kAudioChannelLayoutTag_Quadraphonic
    case 5: tag = kAudioChannelLayoutTag_MPEG_5_0_A
    case 6: tag = kAudioChannelLayoutTag_MPEG_5_1_A
    case 7: tag = kAudioChannelLayoutTag_MPEG_6_1_A
    case 8: tag = kAudioChannelLayoutTag_MPEG_7_1_A
    default: return nil
    }
    guard let layout = AVAudioChannelLayout(layoutTag: tag) else { return nil }
    return AVAudioFormat(standardFormatWithSampleRate: sampleRate, channelLayout: layout)
}

// MARK: - AUAudioUnit subclass

/// Weak wrapper passed as `MooseAuHostSink.user_data` so Rust holds no strong
/// reference cycle on `MooseAUAudioUnit` and teardown in `deinit` is race-free.
private final class MooseAuSinkBox {
    weak var au: MooseAUAudioUnit?
    init(_ au: MooseAUAudioUnit) { self.au = au }
}

/// Lock-free boolean shared between main-thread property setters and the
/// realtime render block.
private final class MooseAuAtomicFlag {
    private let storage: UnsafeMutablePointer<UInt32>

    init(_ initial: Bool = false) {
        storage = UnsafeMutablePointer<UInt32>.allocate(capacity: 1)
        storage.initialize(to: initial ? 1 : 0)
    }

    deinit {
        storage.deinitialize(count: 1)
        storage.deallocate()
    }

    var value: Bool {
        get { au_atomic_load_u32(UnsafePointer(storage)) != 0 }
        set { au_atomic_store_u32(storage, newValue ? 1 : 0) }
    }
}

/// Owns unmanaged render-block scratch allocations for the lifetime of a
/// retained `AUInternalRenderBlock`. Releasing the render block deterministically
/// frees every buffer via `deinit`, and reallocating render resources while an
/// older render block is still retained keeps the old block's scratch alive.
private final class MooseAuRenderScratch {
    let inPtrs: UnsafeMutablePointer<UnsafePointer<Float>?>
    let outPtrs: UnsafeMutablePointer<UnsafeMutablePointer<Float>?>
    let nativeBuf: UnsafeMutablePointer<AuNativeEvent>
    let paramBuf: UnsafeMutablePointer<AuParamEventV2>
    let transportBuf: UnsafeMutablePointer<AuTransportSnapshot>
    let sysexOutScratch: UnsafeMutablePointer<UInt8>
    let sysexOutScratchCap: Int
    let scMaxFrames: Int
    let scCap: Int
    let scScratch: UnsafeMutablePointer<Float>?
    private let scABLRaw: UnsafeMutableRawPointer?
    let scABL: UnsafeMutableAudioBufferListPointer?
    let mainInCap: Int
    let mainInScratch: UnsafeMutablePointer<Float>?
    private let mainInABLRaw: UnsafeMutableRawPointer?
    let mainInABL: UnsafeMutableAudioBufferListPointer?
    let outFallbackScratch: UnsafeMutablePointer<Float>?

    private static func allocateABL(
        maximumBuffers: Int
    ) -> (UnsafeMutableRawPointer, UnsafeMutableAudioBufferListPointer) {
        let byteCount = AudioBufferList.sizeInBytes(maximumBuffers: maximumBuffers)
        let raw = UnsafeMutableRawPointer.allocate(
            byteCount: byteCount,
            alignment: MemoryLayout<AudioBufferList>.alignment)
        memset(raw, 0, byteCount)
        let listPtr = raw.bindMemory(to: AudioBufferList.self, capacity: 1)
        listPtr.pointee.mNumberBuffers = UInt32(maximumBuffers)
        return (raw, UnsafeMutableAudioBufferListPointer(listPtr))
    }

    init(numIn: Int, numOut: Int, hasAudioOutput: Bool, scCh: Int, scMaxFrames: Int) {
        self.inPtrs = UnsafeMutablePointer<UnsafePointer<Float>?>.allocate(capacity: 32)
        self.inPtrs.initialize(repeating: nil, count: 32)
        self.outPtrs = UnsafeMutablePointer<UnsafeMutablePointer<Float>?>.allocate(capacity: 32)
        self.outPtrs.initialize(repeating: nil, count: 32)
        self.nativeBuf = UnsafeMutablePointer<AuNativeEvent>.allocate(capacity: 256)
        self.paramBuf = UnsafeMutablePointer<AuParamEventV2>.allocate(capacity: 256)
        self.transportBuf = UnsafeMutablePointer<AuTransportSnapshot>.allocate(capacity: 1)
        self.sysexOutScratchCap = Int(MOOSE_SYSEX_POOL_PREALLOC) + 2
        self.sysexOutScratch =
            UnsafeMutablePointer<UInt8>.allocate(capacity: self.sysexOutScratchCap)
        self.scMaxFrames = scMaxFrames

        if scCh > 0 {
            self.scCap = scCh
            self.scScratch = UnsafeMutablePointer<Float>.allocate(capacity: scCh * scMaxFrames)
            let (raw, abl) = Self.allocateABL(maximumBuffers: scCh)
            self.scABLRaw = raw
            self.scABL = abl
        } else {
            self.scCap = 0
            self.scScratch = nil
            self.scABLRaw = nil
            self.scABL = nil
        }

        if numIn > 0 {
            self.mainInCap = numIn
            self.mainInScratch = UnsafeMutablePointer<Float>.allocate(capacity: numIn * scMaxFrames)
            let (raw, abl) = Self.allocateABL(maximumBuffers: numIn)
            self.mainInABLRaw = raw
            self.mainInABL = abl
        } else {
            self.mainInCap = 0
            self.mainInScratch = nil
            self.mainInABLRaw = nil
            self.mainInABL = nil
        }

        if hasAudioOutput && numOut > 0 {
            self.outFallbackScratch =
                UnsafeMutablePointer<Float>.allocate(capacity: numOut * scMaxFrames)
        } else {
            self.outFallbackScratch = nil
        }
    }

    deinit {
        outFallbackScratch?.deallocate()
        mainInABLRaw?.deallocate()
        mainInScratch?.deallocate()
        scABLRaw?.deallocate()
        scScratch?.deallocate()
        sysexOutScratch.deallocate()
        transportBuf.deallocate()
        paramBuf.deallocate()
        nativeBuf.deallocate()
        outPtrs.deallocate()
        inPtrs.deallocate()
    }
}

private func mooseCString<T>(_ field: T) -> String {
    withUnsafeBytes(of: field) { raw in
        guard let base = raw.baseAddress?.assumingMemoryBound(to: CChar.self) else { return "" }
        return String(cString: base)
    }
}

private func au3SinkRelease(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud else { return }
    Unmanaged<MooseAuSinkBox>.fromOpaque(ud).release()
}

private func au3SinkBeginEdit(_ ud: UnsafeMutableRawPointer?, _ paramID: UInt32) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkBeginEdit(paramID)
}

private func au3SinkSetParam(_ ud: UnsafeMutableRawPointer?, _ paramID: UInt32, _ value: Float) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkSetParam(paramID, value: value)
}

private func au3SinkEndEdit(_ ud: UnsafeMutableRawPointer?, _ paramID: UInt32) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkEndEdit(paramID)
}

private func au3SinkLatencyChanged(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkLatencyChanged()
}

private func au3SinkTailChanged(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkTailChanged()
}

private func au3SinkParamValuesChanged(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkParamValuesChanged()
}

private func au3SinkParamPresentationChanged(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkParamPresentationChanged()
}

private func au3SinkStateChanged(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkStateChanged()
}

private func au3SinkAudioPortsChanged(_ ud: UnsafeMutableRawPointer?) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkAudioPortsChanged()
}

private func au3SinkRequestResize(_ ud: UnsafeMutableRawPointer?, _ width: UInt32, _ height: UInt32) {
    guard let ud = ud,
          let au = Unmanaged<MooseAuSinkBox>.fromOpaque(ud).takeUnretainedValue().au else { return }
    au.handleSinkRequestResize(width: width, height: height)
}

private final class MooseParamEcho: NSObject {
    let context: UnsafeMutableRawPointer
    let address: AUParameterAddress
    let valueBits: UInt32

    init(_ context: UnsafeMutableRawPointer, _ address: AUParameterAddress, _ value: AUValue) {
        self.context = context
        self.address = address
        self.valueBits = value.bitPattern
    }

    static let key = "com.moose.au3.paramEcho"

    static func withValue(_ context: UnsafeMutableRawPointer, _ address: AUParameterAddress,
                          _ value: AUValue, _ body: () -> Void) {
        let dictionary = Thread.current.threadDictionary
        let previous = dictionary.object(forKey: key)
        dictionary.setObject(MooseParamEcho(context, address, value), forKey: key as NSString)
        defer {
            if let previous = previous {
                dictionary.setObject(previous, forKey: key as NSString)
            } else {
                dictionary.removeObject(forKey: key)
            }
        }
        body()
    }

    static func take(_ context: UnsafeMutableRawPointer, _ address: AUParameterAddress,
                     _ value: AUValue) -> Bool {
        let dictionary = Thread.current.threadDictionary
        guard let echo = dictionary.object(forKey: key) as? MooseParamEcho,
              echo.context == context, echo.address == address,
              echo.valueBits == value.bitPattern else { return false }
        dictionary.removeObject(forKey: key)
        return true
    }
}

class MooseAUAudioUnit: AUAudioUnit {
    private(set) var rustCtx: UnsafeMutableRawPointer?
    private var _sinkBox: MooseAuSinkBox?
    private var _isActive = false
    /// View-controller hook for plugin-initiated editor resizes (`request_resize`).
    var onResizeRequested: ((UInt32, UInt32) -> Void)?

    private var _inputBusArray: AUAudioUnitBusArray!
    private var _outputBusArray: AUAudioUnitBusArray!
    private typealias ParameterTreeState = (tree: AUParameterTree, token: AUParameterObserverToken?)
    private let parameterTreeLock = NSLock()
    private var _parameterTree: ParameterTreeState?
    private var _sampleRate: Double = 44100.0
    private var _maxFrames: UInt32 = 1024
    private let _shimBypass = MooseAuAtomicFlag()

    override init(componentDescription: AudioComponentDescription,
                  options: AudioComponentInstantiationOptions = []) throws {
        try super.init(componentDescription: componentDescription, options: options)
        _maxFrames = maximumFramesToRender

        guard let callbacks = g_callbacks, let descriptor = g_descriptor,
              callbacks.pointee.abi_version == MOOSE_AU_ABI_VERSION else {
            throw NSError(domain: NSOSStatusErrorDomain,
                          code: Int(kAudioUnitErr_FailedInitialization))
        }

        // Require ABI v14 (`create_with_sink` + `process_native_v13` +
        // `begin_output_events_v14`) up front so an older framework binary
        // fails cleanly at initialization instead of returning
        // `kAudio_ParamError` on every render.
        guard callbacks.pointee.create_with_sink != nil,
              callbacks.pointee.process_native_v13 != nil,
              callbacks.pointee.begin_output_events_v14 != nil else {
            logger.error("AU init: plugin binary lacks the ABI v14 render/sink contract; rebuild the framework and appex with the same moose version")
            throw NSError(domain: NSOSStatusErrorDomain,
                          code: Int(kAudioUnitErr_FailedInitialization))
        }

        if let createWithSink = callbacks.pointee.create_with_sink {
            let box = MooseAuSinkBox(self)
            _sinkBox = box
            var sink = MooseAuHostSink()
            sink.size = UInt32(MemoryLayout<MooseAuHostSink>.size)
            sink.user_data = Unmanaged.passRetained(box).toOpaque()
            sink.release_user_data = au3SinkRelease
            sink.begin_edit = au3SinkBeginEdit
            sink.set_param = au3SinkSetParam
            sink.end_edit = au3SinkEndEdit
            sink.latency_changed = au3SinkLatencyChanged
            sink.tail_changed = au3SinkTailChanged
            sink.param_values_changed = au3SinkParamValuesChanged
            sink.param_presentation_changed = au3SinkParamPresentationChanged
            sink.request_resize = au3SinkRequestResize
            sink.state_changed = au3SinkStateChanged
            sink.audio_ports_changed = au3SinkAudioPortsChanged
            rustCtx = createWithSink(&sink)
        }
        guard rustCtx != nil else {
            throw NSError(domain: NSOSStatusErrorDomain,
                          code: Int(kAudioUnitErr_FailedInitialization))
        }
        logger.info("AU init: in=\(descriptor.pointee.num_inputs) out=\(descriptor.pointee.num_outputs)")
        let numIn = descriptor.pointee.num_inputs
        let numOut = descriptor.pointee.num_outputs

        if numIn > 0 {
            guard let inputFmt = mooseAudioFormat(sampleRate: 44100, channels: numIn) else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
            // Bus 0 is the main input. A declared sidechain adds bus 1 so
            // the host can route a separate source to it; the render block
            // pulls it and concatenates its channels after the main ones.
            let mainBus = try AUAudioUnitBus(format: inputFmt)
            mainBus.name = "Input"
            var inBusses = [mainBus]
            let scChans = descriptor.pointee.sidechain_in_channels
            if scChans > 0 {
                guard let scFmt = mooseAudioFormat(sampleRate: 44100, channels: scChans) else {
                    throw NSError(domain: NSOSStatusErrorDomain,
                                  code: Int(kAudioUnitErr_FormatNotSupported))
                }
                let scBus = try AUAudioUnitBus(format: scFmt)
                scBus.name = "Sidechain"
                inBusses.append(scBus)
            }
            _inputBusArray = AUAudioUnitBusArray(audioUnit: self, busType: .input, busses: inBusses)
        } else {
            _inputBusArray = AUAudioUnitBusArray(audioUnit: self, busType: .input, busses: [])
        }

        // Even `aumi` (MIDI Processor, num_outputs=0) needs an
        // output bus: Apple's AUv3 framework uses it to negotiate
        // the sample rate for MIDI timing, and rejects plugins
        // with an empty output bus array via -10868
        // (kAudioUnitErr_FormatNotSupported) at instantiation.
        // The output bus exists purely so the framework can read a
        // sample rate from its format - no audio is ever written
        // to it. The render block below memsets the output buffer
        // to 0 for aumi plugins to satisfy strict hosts that audit
        // for stale data.
        // (numOut=0 in `render()` skips the output pointer setup).
        let outChans = numOut > 0 ? numOut : 2
        guard let outputFmt = mooseAudioFormat(sampleRate: 44100, channels: outChans) else {
            throw NSError(domain: NSOSStatusErrorDomain,
                          code: Int(kAudioUnitErr_FormatNotSupported))
        }
        let outBus = try AUAudioUnitBus(format: outputFmt)
        _outputBusArray = AUAudioUnitBusArray(audioUnit: self, busType: .output, busses: [outBus])

        replaceParameterTree(notify: false)

    }

    deinit {
        _sinkBox?.au = nil
        if let ctx = rustCtx, let callbacks = g_callbacks {
            if _isActive, mooseAbiTailVersion(callbacks) >= 13,
               let setActive = callbacks.pointee.set_active {
                _isActive = false
                setActive(ctx, 0)
            }
            callbacks.pointee.destroy(ctx)
        }
    }

    override var contextName: String? {
        didSet {
            guard let ctx = rustCtx, let cb = g_callbacks,
                  mooseAbiTailVersion(cb) >= 13,
                  let setContextName = cb.pointee.set_context_name else { return }
            if let name = contextName {
                name.withCString { cstr in
                    setContextName(ctx, cstr)
                }
            } else {
                setContextName(ctx, nil)
            }
        }
    }

    // MARK: - MooseAuHostSink handlers (main queue)

    private func setParameterFromRust(_ param: AUParameter, value: AUValue,
                                      originator: AUParameterObserverToken?,
                                      eventType: AUParameterAutomationEventType) {
        guard let ctx = rustCtx else { return }
        MooseParamEcho.withValue(ctx, param.address, value) {
            param.setValue(value, originator: originator, atHostTime: 0, eventType: eventType)
        }
    }

    fileprivate func handleSinkBeginEdit(_ paramID: UInt32) {
        guard let state = currentParameterTree(),
              let param = state.tree.parameter(withAddress: AUParameterAddress(paramID)) else { return }
        setParameterFromRust(param, value: param.value, originator: state.token, eventType: .touch)
    }

    fileprivate func handleSinkSetParam(_ paramID: UInt32, value: Float) {
        guard let state = currentParameterTree(),
              let param = state.tree.parameter(withAddress: AUParameterAddress(paramID)) else { return }
        setParameterFromRust(param, value: AUValue(value), originator: state.token, eventType: .value)
    }

    fileprivate func handleSinkEndEdit(_ paramID: UInt32) {
        guard let state = currentParameterTree(),
              let param = state.tree.parameter(withAddress: AUParameterAddress(paramID)) else { return }
        setParameterFromRust(param, value: param.value, originator: state.token, eventType: .release)
    }

    fileprivate func handleSinkLatencyChanged() {
        willChangeValue(forKey: "latency")
        didChangeValue(forKey: "latency")
    }

    fileprivate func handleSinkTailChanged() {
        willChangeValue(forKey: "tailTime")
        didChangeValue(forKey: "tailTime")
    }

    fileprivate func handleSinkParamValuesChanged() {
        syncParameterTreeFromRust()
        willChangeValue(forKey: "allParameterValues")
        didChangeValue(forKey: "allParameterValues")
    }

    fileprivate func handleSinkParamPresentationChanged() {
        replaceParameterTree(notify: true)
    }

    fileprivate func handleSinkStateChanged() {
        // Hosts that observe `fullState` re-save it and mark the project dirty.
        willChangeValue(forKey: "fullState")
        didChangeValue(forKey: "fullState")
    }

    fileprivate func handleSinkAudioPortsChanged() {
        willChangeValue(forKey: "channelCapabilities")
        didChangeValue(forKey: "channelCapabilities")
    }

    fileprivate func handleSinkRequestResize(width: UInt32, height: UInt32) {
        onResizeRequested?(width, height)
    }

    override var inputBusses: AUAudioUnitBusArray { _inputBusArray }
    override var outputBusses: AUAudioUnitBusArray { _outputBusArray }

    // MARK: - AU v3 view resizing

    /// Accept every view configuration the host proposes. This is what
    /// surfaces the resize / expand affordance in hosts like GarageBand -
    /// without it the host treats the AU v3 view as a single fixed size and
    /// never offers to enlarge it, regardless of the `resizable`
    /// AudioComponents tag. Returning all indices says "we can render at any
    /// size the host offers"; the embedded editor reflows to the host bounds
    /// in the view controller's layout pass (`fitGUIToSafeArea`).
    override func supportedViewConfigurations(
        _ availableViewConfigurations: [AUAudioUnitViewConfiguration]
    ) -> IndexSet {
        IndexSet(integersIn: availableViewConfigurations.indices)
    }

    /// Host picked one of the configurations reported above. The hosted view
    /// tracks its parent's bounds and refits on the next layout pass, so this
    /// only needs to exist for the host's `select` call to succeed.
    override func select(_ viewConfiguration: AUAudioUnitViewConfiguration) {}

    override var parameterTree: AUParameterTree? {
        get { currentParameterTree()?.tree }
        set { setParameterTree(newValue.map { (tree: $0, token: nil) }) }
    }

    private func currentParameterTree() -> ParameterTreeState? {
        parameterTreeLock.lock()
        defer { parameterTreeLock.unlock() }
        return _parameterTree
    }

    private func setParameterTree(_ state: ParameterTreeState?) {
        parameterTreeLock.lock()
        // Keep the displaced tree live until its observer closures can be
        // released outside the lock.
        let previous = _parameterTree
        _parameterTree = state
        parameterTreeLock.unlock()
        withExtendedLifetime(previous) {}
    }

    /// MIDI output ports exposed to the host, gated on the plugin's
    /// `emits_midi` capability (`has_midi_output` in the descriptor;
    /// note-effect default, overridable via `midi_output` in
    /// moose.toml). `aumi` MIDI Processors must advertise one for
    /// Apple's AU infrastructure to accept instantiation; an
    /// instrument or effect that opts in gets one too, and a plugin
    /// that emits no MIDI returns an empty array so hosts don't
    /// surface a phantom port.
    override var midiOutputNames: [String] {
        guard let d = g_descriptor?.pointee, d.has_midi_output != 0 else { return [] }
        // One named output per declared MIDI output port. The plugin
        // routes each event to a port via `Event::port`, which the
        // render drain passes as the `cable` to `midiOutputEventBlock`.
        // Numbered only when there's more than one, so the common
        // single-port case keeps the plain "MIDI Out" label.
        let n = max(1, Int(d.midi_output_ports))
        if n == 1 { return ["MIDI Out"] }
        return (1...n).map { "MIDI Out \($0)" }
    }

    override var virtualMIDICableCount: Int {
        Int(g_descriptor?.pointee.midi_input_ports ?? 0)
    }

    /// MIDI protocol the host delivers *input* in. Declaring 2.0 makes the
    /// host send native UMP MIDI 2.0 (NoteOn2 / PerNoteCC / ...) through the
    /// render-event MIDI list, which the Rust side decodes; declaring 1.0
    /// makes the host down-convert first. Gated on `midi2_input` only - a
    /// 1.0->2.0 promoter (`midi2_output` without `midi2_input`) wants 1.0
    /// input it can read, and emits 2.0 on its own *output* stream, which is
    /// negotiated separately (see the output drain below). A plugin that
    /// didn't ask for MIDI 2.0 input never sees the 2.0 variants - the same
    /// contract as CLAP (which only advertises `CLAP_NOTE_DIALECT_MIDI2`
    /// when opted in). Without this override the default is 1.0, so the Rust
    /// 2.0 decode path would stay dormant.
    @available(macOS 12.0, iOS 15.0, *)
    override var audioUnitMIDIProtocol: MIDIProtocolID {
        if let d = g_descriptor?.pointee, d.midi2_input != 0 {
            return ._2_0
        }
        return ._1_0
    }

    private func replaceParameterTree(notify: Bool) {
        guard let state = buildParameterTree() else { return }
        if notify { willChangeValue(forKey: "parameterTree") }
        setParameterTree(state)
        if notify { didChangeValue(forKey: "parameterTree") }
    }

    private func buildParameterTree() -> ParameterTreeState? {
        guard let callbacks = g_callbacks, let rawCtx = rustCtx else { return nil }
        if let (begin, end) = mooseAuParamSnapshotFunctions(callbacks) {
            begin(rawCtx)
            defer { end() }
            return buildParameterTreeBody(callbacks: callbacks, rawCtx: rawCtx)
        }
        return buildParameterTreeBody(callbacks: callbacks, rawCtx: rawCtx)
    }

    private func buildParameterTreeBody(
        callbacks: UnsafePointer<AuCallbacks>,
        rawCtx: UnsafeMutableRawPointer
    ) -> ParameterTreeState? {
        let cb = callbacks.pointee
        var params: [AUParameter] = []
        var groups: [String: [AUParameter]] = [:]
        var groupOrder: [String] = []

        func auUnitFor(_ unitStr: String, stepCount: UInt32) -> AudioUnitParameterUnit {
            if stepCount == 1 { return .boolean }
            if stepCount > 1 { return .indexed }
            switch unitStr {
            case "Hz": return .hertz
            case "dB": return .decibels
            case "s": return .seconds
            case "ms": return .milliseconds
            case "%": return .percent
            case "st": return .relativeSemiTones
            case "ct": return .cents
            case "oct": return .octaves
            case "°": return .degrees
            case "x": return .rate
            case ":1": return .ratio
            default: return .generic
            }
        }

        func appendParameter(
            id: UInt32, name: String, group: String, unitStr: String,
            minVal: Double, maxVal: Double, defaultVal: Double,
            stepCount: UInt32, readOnly: Bool, hidden: Bool, canRamp: Bool
        ) {
            let auUnit = auUnitFor(unitStr, stepCount: stepCount)
            var valueStrings: [String]? = nil
            if stepCount >= 1 && stepCount <= 1024 {
                var names: [String] = []
                for step in 0...stepCount {
                    let plain = minVal + (maxVal - minVal) * Double(step) / Double(stepCount)
                    var buf = [CChar](repeating: 0, count: 128)
                    let len = cb.param_format_value(rawCtx, id, plain, &buf, 128)
                    names.append(len > 0 ? String(cString: buf) : "\(step)")
                }
                valueStrings = names
            }
            var parameterFlags: AudioUnitParameterOptions = [.flag_IsReadable]
            if !readOnly {
                parameterFlags.insert(.flag_IsWritable)
            }
            if hidden {
                parameterFlags.insert(.flag_ExpertMode)
            }
            if canRamp {
                parameterFlags.insert(.flag_CanRamp)
                parameterFlags.insert(.flag_IsHighResolution)
            }
            let param = AUParameterTree.createParameter(
                withIdentifier: "param\(id)", name: name,
                address: AUParameterAddress(id),
                min: AUValue(minVal), max: AUValue(maxVal),
                unit: auUnit, unitName: nil,
                flags: parameterFlags,
                valueStrings: valueStrings, dependentParameters: nil)
            param.value = AUValue(cb.param_get_value(rawCtx, id))
            if group.isEmpty { params.append(param) }
            else {
                if groups[group] == nil { groupOrder.append(group) }
                groups[group, default: []].append(param)
            }
        }

        if let paramIdsFn = cb.param_ids,
           let paramInfoFn = cb.param_info_by_id {
            let count = Int(paramIdsFn(rawCtx, nil, 0))
            if count > 0 {
                var ids = [UInt32](repeating: 0, count: count)
                let actual = Int(paramIdsFn(rawCtx, &ids, UInt32(count)))
                for id in ids.prefix(min(actual, count)) {
                    var pi = AuParamInfoOut()
                    guard paramInfoFn(rawCtx, id, &pi) != 0 else { continue }
                    appendParameter(
                        id: pi.id,
                        name: mooseCString(pi.name),
                        group: mooseCString(pi.group),
                        unitStr: mooseCString(pi.unit),
                        minVal: pi.min,
                        maxVal: pi.max,
                        defaultVal: pi.default_value,
                        stepCount: pi.step_count,
                        readOnly: (pi.flags & UInt32(AU_PARAM_FLAG_READ_ONLY)) != 0,
                        hidden: (pi.flags & UInt32(AU_PARAM_FLAG_HIDDEN)) != 0,
                        canRamp: (pi.flags & UInt32(AU_PARAM_FLAG_CAN_RAMP)) != 0)
                }
            }
        }

        var children: [AUParameterNode] = params
        for gn in groupOrder {
            children.append(AUParameterTree.createGroup(withIdentifier: gn, name: gn, children: groups[gn]!))
        }
        let tree = AUParameterTree.createTree(withChildren: children)
        tree.implementorValueObserver = { [weak self] p, v in
            guard let self = self, let ctx = self.rustCtx,
                  !MooseParamEcho.take(ctx, p.address, v) else { return }
            cb.param_set_value(ctx, UInt32(p.address), Double(v))
        }
        tree.implementorValueProvider = { [weak self] p in
            guard let self = self, let ctx = self.rustCtx else { return p.minValue }
            return AUValue(cb.param_get_value(ctx, UInt32(p.address)))
        }
        tree.implementorStringFromValueCallback = { [weak self] p, vp in
            let val = vp?.pointee ?? p.value
            guard let self = self, let ctx = self.rustCtx else {
                return String(format: "%.2f", val)
            }
            var buf = [CChar](repeating: 0, count: 128)
            let len = cb.param_format_value(ctx, UInt32(p.address), Double(val), &buf, 128)
            return len > 0 ? String(cString: buf) : String(format: "%.2f", val)
        }
        tree.implementorValueFromStringCallback = { [weak self] p, str in
            // `param_parse_value` is an ABI v5 tail callback: on an older
            // plugin binary the pointer is past its tail, so gate on the
            // version and fall back to a plain float parse (what AU does
            // by default) rather than calling through it.
            if let self = self, let ctx = self.rustCtx, mooseAbiTailVersion(callbacks) >= 5 {
                var plain = 0.0
                let ok = str.withCString { cstr in
                    cb.param_parse_value(ctx, UInt32(p.address), cstr, &plain)
                }
                if ok != 0 { return AUValue(plain) }
            }
            return AUValue(Float(str) ?? p.value)
        }
        return (tree, tree.token(byAddingParameterObserver: { _, _ in }))
    }

    // MARK: Render

    private func layoutSupported(
        inChannels: UInt32,
        outChannels: UInt32,
        descriptor d: AuPluginDescriptor
    ) -> Bool {
        if d.num_layouts > 0, let ins = d.layout_in_channels, let outs = d.layout_out_channels {
            for i in 0..<Int(d.num_layouts) {
                let inMatch = d.num_inputs == 0 ? (ins[i] == 0) : (Int(ins[i]) == Int(inChannels))
                let outMatch = d.num_outputs == 0 ? true : (Int(outs[i]) == Int(outChannels))
                if inMatch && outMatch { return true }
            }
            return false
        }
        if d.num_inputs == 0 && d.num_outputs == 0 {
            return true
        }
        if d.num_inputs == 0 {
            return outChannels == d.num_outputs
        }
        if d.num_outputs == 0 {
            return inChannels == d.num_inputs
        }
        return inChannels == d.num_inputs && outChannels == d.num_outputs
    }

    override func allocateRenderResources() throws {
        guard let d = g_descriptor?.pointee else {
            throw NSError(domain: NSOSStatusErrorDomain,
                          code: Int(kAudioUnitErr_FailedInitialization))
        }
        // Derive the active sample rate the same way AUv2 does:
        // - Audio-producing plugins (effects, instruments): output bus 0.
        // - Input-only plugins (analyzers/meters, num_outputs == 0): input bus 0,
        //   since output bus 0 is a transport-only dummy bus kept at 44.1 kHz
        //   unless a host explicitly reconfigures it.
        // - MIDI-only plugins (aumi, num_inputs == 0 && num_outputs == 0): the
        //   dummy output bus carries the host's negotiated MIDI timing clock.
        let rate: Double
        var inChannels: UInt32 = 0
        let outChannels: UInt32
        if d.num_outputs > 0 {
            guard _outputBusArray.count > 0 else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
            let outFmt = _outputBusArray[0].format
            guard outFmt.isStandard, outFmt.sampleRate.isFinite, outFmt.sampleRate > 0 else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
            rate = outFmt.sampleRate
            outChannels = UInt32(outFmt.channelCount)
            if _inputBusArray.count > 0 {
                let inFmt = _inputBusArray[0].format
                guard inFmt.isStandard,
                      inFmt.sampleRate.isFinite,
                      inFmt.sampleRate == rate else {
                    throw NSError(domain: NSOSStatusErrorDomain,
                                  code: Int(kAudioUnitErr_FormatNotSupported))
                }
                inChannels = UInt32(inFmt.channelCount)
            }
        } else if _inputBusArray.count > 0 {
            let inFmt = _inputBusArray[0].format
            guard inFmt.isStandard, inFmt.sampleRate.isFinite, inFmt.sampleRate > 0 else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
            rate = inFmt.sampleRate
            inChannels = UInt32(inFmt.channelCount)
            outChannels = 0
        } else {
            guard _outputBusArray.count > 0 else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
            let outFmt = _outputBusArray[0].format
            guard outFmt.isStandard, outFmt.sampleRate.isFinite, outFmt.sampleRate > 0 else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
            rate = outFmt.sampleRate
            outChannels = 0
        }
        guard layoutSupported(inChannels: inChannels, outChannels: outChannels, descriptor: d) else {
            throw NSError(domain: NSOSStatusErrorDomain,
                          code: Int(kAudioUnitErr_FormatNotSupported))
        }
        if _inputBusArray.count > 1, _inputBusArray[1].isEnabled {
            let scFmt = _inputBusArray[1].format
            guard scFmt.isStandard,
                  scFmt.sampleRate.isFinite,
                  scFmt.sampleRate == rate,
                  UInt32(scFmt.channelCount) == d.sidechain_in_channels else {
                throw NSError(domain: NSOSStatusErrorDomain,
                              code: Int(kAudioUnitErr_FormatNotSupported))
            }
        }

        try super.allocateRenderResources()
        _sampleRate = rate
        _maxFrames = maximumFramesToRender
        if let ctx = rustCtx, let cb = g_callbacks {
            if mooseAbiTailVersion(cb) >= 4 {
                let mode: UInt32 = isRenderingOffline ? 2 : 0
                cb.pointee.set_render_mode(ctx, mode)
            }
            if let resetChecked = mooseAuResetCheckedFunction(cb) {
                if resetChecked(ctx, _sampleRate, _maxFrames) == 0 {
                    super.deallocateRenderResources()
                    throw NSError(domain: NSOSStatusErrorDomain,
                                  code: Int(kAudioUnitErr_FailedInitialization))
                }
            } else {
                cb.pointee.reset(ctx, _sampleRate, _maxFrames)
            }
            if mooseAbiTailVersion(cb) >= 13, let setActive = cb.pointee.set_active {
                setActive(ctx, 1)
                _isActive = true
            }
        }
    }

    override func reset() {
        super.reset()
        guard _isActive, renderResourcesAllocated, let ctx = rustCtx, let cb = g_callbacks else { return }
        // Use the prepared format and direct callback. Symbol lookup belongs to allocation.
        cb.pointee.reset(ctx, _sampleRate, _maxFrames)
    }

    override func deallocateRenderResources() {
        if _isActive, let ctx = rustCtx, let cb = g_callbacks,
           mooseAbiTailVersion(cb) >= 13, let setActive = cb.pointee.set_active {
            _isActive = false
            setActive(ctx, 0)
        }
        super.deallocateRenderResources()
    }

    private static func render(
        ctx: UnsafeMutableRawPointer, cb: UnsafePointer<AuCallbacks>,
        numIn: UInt32, numOut: UInt32,
        hasAudioOutput: Bool,
        timestamp: UnsafePointer<AudioTimeStamp>, frameCount: UInt32,
        maxFrames: UInt32,
        outputData: UnsafeMutablePointer<AudioBufferList>,
        events: UnsafePointer<AURenderEvent>?, pull: AURenderPullInputBlock?,
        scratch: MooseAuRenderScratch,
        scCh: Int,
        mainInputEnabled: Bool,
        sidechainEnabled: Bool,
        mainOutputEnabled: Bool,
        bypassParamID: UInt32,
        shimBypass: MooseAuAtomicFlag,
        musicalContext: AUHostMusicalContextBlock?,
        transportState: AUHostTransportStateBlock?,
        midiOutputBlock: AUMIDIOutputEventBlock?,
        // Type-erased `AUMIDIEventListBlock?` (the UMP output block).
        // Passed as `Any?` so this signature doesn't reference the
        // macOS-12 / iOS-15-only type; cast back under `#available`.
        midiOutputListBlock: Any?,
        midiOutputProtocol: UInt32
    ) -> AUAudioUnitStatus {
        let scMaxFrames = scratch.scMaxFrames
        // Reject a block larger than the allocated maximum (or scratch stride):
        // passing frameCount > maxFrames into Rust would either overrun scratch
        // or fail pre-allocated RT block bounds. Mirrors the v2 shim's
        // kAudioUnitErr_TooManyFramesToProcess guard (au_v2_shim.c).
        if frameCount > maxFrames || frameCount > UInt32(scMaxFrames) {
            return kAudioUnitErr_TooManyFramesToProcess
        }
        let byteCount = Int(frameCount) * MemoryLayout<Float>.size
        guard let byteCountU32 = UInt32(exactly: byteCount) else {
            return kAudioUnitErr_TooManyFramesToProcess
        }
        let inPtrs = scratch.inPtrs
        let outPtrs = scratch.outPtrs
        let nativeBuf = scratch.nativeBuf
        let paramBuf = scratch.paramBuf
        let transportBuf = scratch.transportBuf
        let sysexOutScratch = scratch.sysexOutScratch
        let sysexOutScratchCap = scratch.sysexOutScratchCap
        let abl = UnsafeMutableAudioBufferListPointer(outputData)
        if !hasAudioOutput {
            // AUv3 requires a dummy output bus for input-only and MIDI-only
            // units. It is transport-only: silence the host's negotiated
            // buffers here, but never expose their arbitrary width to Rust.
            for index in 0..<abl.count {
                let buffer = abl[index]
                let requestedBytes = Int(frameCount)
                    * max(Int(buffer.mNumberChannels), 1)
                    * MemoryLayout<Float>.size
                let bytes = min(requestedBytes, Int(buffer.mDataByteSize))
                if bytes > 0, let data = buffer.mData {
                    memset(data, 0, bytes)
                }
            }
        }
        var mainInputPulled = false
        if numIn > 0, let mainInScratch = scratch.mainInScratch, let mainInABL = scratch.mainInABL {
            // Pull bus 0 into dedicated scratch rather than outputData so we
            // never hand null output storage to `pull` or allow `pull` to
            // replace host-owned output pointers. Restore mNumberBuffers each
            // block in case an earlier upstream pull mutated it downward.
            mainInABL.unsafeMutablePointer.pointee.mNumberBuffers = UInt32(scratch.mainInCap)
            for c in 0..<scratch.mainInCap {
                mainInABL[c] = AudioBuffer(
                    mNumberChannels: 1,
                    mDataByteSize: byteCountU32,
                    mData: UnsafeMutableRawPointer(
                        mainInScratch.advanced(by: c * scMaxFrames)))
            }
            if mainInputEnabled, let pull = pull {
                var f = AudioUnitRenderActionFlags()
                let s = pull(&f, timestamp, frameCount, 0, mainInABL.unsafeMutablePointer)
                if s != noErr { return s }
                mainInputPulled = true
            }
        }
        var numNative: UInt32 = 0
        var nativeOverflow: UInt32 = 0
        var numParam: UInt32 = 0
        var paramOverflow: UInt32 = 0
        let sampleTime = timestamp.pointee.mSampleTime
        guard sampleTime.isFinite,
              sampleTime.rounded(.towardZero) == sampleTime,
              sampleTime >= Double(Int64.min),
              sampleTime < Double(Int64.max) else {
            return kAudio_ParamError
        }
        let bufStart = Int64(sampleTime)
        let maxAbsoluteOffset: UInt32 = bufStart < 0
            ? UInt32.max
            : UInt32(clamping: Int64.max - bufStart)
        var ev = events
        while let event = ev {
            let head = event.pointee.head
            if head.eventType == .MIDI {
                let native = UnsafeRawPointer(event).assumingMemoryBound(to: AUMIDIEvent.self)
                let m = native.pointee
                guard let offset = sampleOffset(m.eventSampleTime, bufStart, frameCount),
                      m.length > 0, m.length <= 3 else { return kAudio_ParamError }
                if numNative < 256 {
                    var out = AuNativeEvent()
                    out.sample_offset = offset
                    out.port = UInt16(m.cable)
                    out.kind = UInt8(AU_NATIVE_EVENT_MIDI1)
                    out.data_len = UInt32(m.length)
                    out.midi = m.data
                    nativeBuf[Int(numNative)] = out
                    numNative += 1
                } else {
                    nativeOverflow = 1
                }
            } else if head.eventType.rawValue == kAURenderEventMIDISysExRaw {
                let native = UnsafeRawPointer(event).assumingMemoryBound(to: AUMIDIEvent.self)
                let m = native.pointee
                let data = UnsafeRawPointer(native).advanced(by: auMIDIDataOffset)
                    .assumingMemoryBound(to: UInt8.self)
                guard let offset = sampleOffset(m.eventSampleTime, bufStart, frameCount),
                      m.length >= 2,
                      data[0] == 0xF0,
                      data[Int(m.length) - 1] == 0xF7 else {
                    return kAudio_ParamError
                }
                if numNative < 256 {
                    var out = AuNativeEvent()
                    out.sample_offset = offset
                    out.port = UInt16(m.cable)
                    out.kind = UInt8(AU_NATIVE_EVENT_SYSEX)
                    out.data_len = UInt32(m.length)
                    out.sysex = data
                    nativeBuf[Int(numNative)] = out
                    numNative += 1
                } else {
                    nativeOverflow = 1
                }
            } else if head.eventType.rawValue == kAURenderEventMIDIEventListRaw {
                guard forwardMIDIEventList(
                    event: event,
                    bufStart: bufStart,
                    frameCount: frameCount,
                    nativeBuf: nativeBuf,
                    nativeCount: &numNative,
                    overflow: &nativeOverflow) else { return kAudio_ParamError }
            } else if head.eventType == .parameter {
                let p = event.pointee.parameter
                guard let offset = sampleOffset(p.eventSampleTime, bufStart, frameCount),
                      let paramID = UInt32(exactly: p.parameterAddress)
                else { return kAudio_ParamError }
                if numParam < 256 {
                    paramBuf[Int(numParam)] = AuParamEventV2(
                        start_offset: Int32(offset),
                        duration_frames: 0,
                        param_id: paramID,
                        flags: UInt32(AU_PARAM_EVENT_EXACT_OFFSET),
                        start_value: p.value,
                        end_value: p.value)
                    numParam += 1
                } else {
                    paramOverflow = 1
                }
            } else if head.eventType == .parameterRamp {
                // A ramp can start before `bufStart` (negative relative offset)
                // when it continues from a previous render slice. Preserve its
                // exact signed offset, target and duration so Rust can identify
                // a repeated ramp and resume from its retained boundary value.
                let p = event.pointee.parameter
                let (rel, overflow) = p.eventSampleTime.subtractingReportingOverflow(bufStart)
                guard !overflow,
                      let startOffset = Int32(exactly: rel),
                      let paramID = UInt32(exactly: p.parameterAddress)
                else { return kAudio_ParamError }
                if numParam < 256 {
                    paramBuf[Int(numParam)] = AuParamEventV2(
                        start_offset: startOffset,
                        duration_frames: p.rampDurationSampleFrames,
                        param_id: paramID,
                        flags: 0,
                        start_value: p.value,
                        end_value: p.value)
                    numParam += 1
                } else {
                    paramOverflow = 1
                }
            } else {
                return kAudioUnitErr_FormatNotSupported
            }
            ev = UnsafePointer(head.next)
        }
        let bufCount = abl.count
        // The host may run a multi-layout plugin at a narrower width than
        // its first declared layout (the descriptor's numIn / numOut), so
        // the negotiated bus - reflected in the buffer count - is the
        // authority. Clamp to it and hand the plugin the real widths, not
        // the descriptor's, so it never sees nil channel pointers.
        let actualOut = hasAudioOutput ? UInt32(min(Int(numOut), min(bufCount, 32))) : 0
        for i in 0..<32 { inPtrs[i] = nil; outPtrs[i] = nil }
        let actualIn: UInt32 = numIn > 0 ? min(numIn, 32) : 0
        if actualIn > 0, let mainInScratch = scratch.mainInScratch, let mainInABL = scratch.mainInABL {
            if mainInputPulled {
                let pulledCount = min(mainInABL.count, scratch.mainInCap)
                for c in 0..<Int(actualIn) {
                    let dst = mainInScratch.advanced(by: c * scMaxFrames)
                    if c < pulledCount,
                       let pulledData = mainInABL[c].mData,
                       Int(mainInABL[c].mDataByteSize) >= byteCount {
                        inPtrs[c] = UnsafePointer(pulledData.assumingMemoryBound(to: Float.self))
                    } else if c < pulledCount {
                        let have = mainInABL[c].mData != nil
                            ? min(Int(mainInABL[c].mDataByteSize), byteCount) : 0
                        if have > 0, let pulledData = mainInABL[c].mData,
                           pulledData != UnsafeMutableRawPointer(dst) {
                            memcpy(dst, pulledData, have)
                        }
                        if have < byteCount {
                            memset(UnsafeMutableRawPointer(dst).advanced(by: have), 0, byteCount - have)
                        }
                        inPtrs[c] = UnsafePointer(dst)
                    } else {
                        if byteCount > 0 {
                            memset(dst, 0, byteCount)
                        }
                        inPtrs[c] = UnsafePointer(dst)
                    }
                }
            } else {
                for c in 0..<Int(actualIn) {
                    let dst = mainInScratch.advanced(by: c * scMaxFrames)
                    if byteCount > 0 {
                        memset(dst, 0, byteCount)
                    }
                    inPtrs[c] = UnsafePointer(dst)
                }
            }
        }
        for c in 0..<Int(actualOut) {
            if let hostOut = abl[c].mData {
                if Int(abl[c].mDataByteSize) < byteCount {
                    return kAudio_ParamError
                }
                abl[c].mDataByteSize = byteCountU32
                outPtrs[c] = hostOut.assumingMemoryBound(to: Float.self)
            } else if let fallback = scratch.outFallbackScratch {
                let dst = fallback.advanced(by: c * scMaxFrames)
                abl[c].mData = UnsafeMutableRawPointer(dst)
                abl[c].mDataByteSize = byteCountU32
                outPtrs[c] = dst
            } else {
                return kAudio_ParamError
            }
        }

        // Shim-level bypass (no IS_BYPASS param, effect with audio input):
        // route main input directly to output without invoking DSP, zeroing
        // outputs past the input width. Parameter automation still lands so
        // the plugin resumes from the host's latest values; MIDI is dropped.
        if bypassParamID == UInt32.max && actualIn > 0 && shimBypass.value {
            if paramOverflow != 0 {
                return kAudioUnitErr_MIDIOutputBufferFull
            }
            for i in 0..<Int(numParam) {
                cb.pointee.param_set_value(ctx, paramBuf[i].param_id, Double(paramBuf[i].end_value))
            }
            let copyCount = min(Int(actualIn), Int(actualOut))
            for c in 0..<copyCount {
                if byteCount > 0, let src = inPtrs[c], let dst = outPtrs[c] {
                    memmove(dst, src, byteCount)
                }
            }
            for c in copyCount..<Int(actualOut) {
                if byteCount > 0, let dst = outPtrs[c] {
                    memset(dst, 0, byteCount)
                }
            }
            return noErr
        }

        // Pull the sidechain input (bus 1) only after the host enables it,
        // then append its fixed-width channels so the flat array stays
        // [main..., sidechain...]. A disabled or failed pull reads zeroed
        // scratch (never potentially replaced pointers from a failed pull).
        var scActual = 0
        if scCh > 0, let scScratch = scratch.scScratch, let scABL = scratch.scABL {
            scABL.unsafeMutablePointer.pointee.mNumberBuffers = UInt32(scratch.scCap)
            for c in 0..<scratch.scCap {
                scABL[c] = AudioBuffer(
                    mNumberChannels: 1,
                    mDataByteSize: byteCountU32,
                    mData: UnsafeMutableRawPointer(scScratch.advanced(by: c * scMaxFrames)))
            }
            var pulled = false
            if sidechainEnabled, let pull = pull {
                var f = AudioUnitRenderActionFlags()
                pulled = pull(&f, timestamp, frameCount, 1, scABL.unsafeMutablePointer) == noErr
            }
            let n = min(scCh, max(0, 32 - Int(actualIn)))
            if pulled {
                let pulledCount = min(scABL.count, scratch.scCap)
                for c in 0..<n {
                    let dst = scScratch.advanced(by: c * scMaxFrames)
                    if c < pulledCount,
                       let pulledData = scABL[c].mData,
                       Int(scABL[c].mDataByteSize) >= byteCount {
                        inPtrs[Int(actualIn) + c] =
                            UnsafePointer(pulledData.assumingMemoryBound(to: Float.self))
                    } else if c < pulledCount {
                        let have = scABL[c].mData != nil
                            ? min(Int(scABL[c].mDataByteSize), byteCount) : 0
                        if have > 0, let pulledData = scABL[c].mData,
                           pulledData != UnsafeMutableRawPointer(dst) {
                            memcpy(dst, pulledData, have)
                        }
                        if have < byteCount {
                            memset(UnsafeMutableRawPointer(dst).advanced(by: have), 0, byteCount - have)
                        }
                        inPtrs[Int(actualIn) + c] = UnsafePointer(dst)
                    } else {
                        if byteCount > 0 {
                            memset(dst, 0, byteCount)
                        }
                        inPtrs[Int(actualIn) + c] = UnsafePointer(dst)
                    }
                }
            } else {
                for c in 0..<n {
                    let dst = scScratch.advanced(by: c * scMaxFrames)
                    if byteCount > 0 {
                        memset(dst, 0, byteCount)
                    }
                    inPtrs[Int(actualIn) + c] = UnsafePointer(dst)
                }
            }
            scActual = n
        }

        // Fill the transport snapshot from the host-provided blocks.
        // Both are optional: hosts that don't place the plugin in a
        // musical context leave them nil.
        transportBuf.pointee = AuTransportSnapshot(
            valid: 0, playing: 0, recording: 0, loop_active: 0,
            time_sig_num: 0, time_sig_den: 0,
            tempo: 0, position_samples: 0, position_beats: 0,
            bar_start_beats: 0, loop_start_beats: 0, loop_end_beats: 0)
        if let musical = musicalContext {
            var tempo: Double = 0
            var tsigNum: Double = 0
            var tsigDen: Int = 0
            var beat: Double = 0
            var nextBeat: Int = 0
            var downbeat: Double = 0
            if musical(&tempo, &tsigNum, &tsigDen, &beat, &nextBeat, &downbeat) {
                transportBuf.pointee.tempo = tempo
                transportBuf.pointee.time_sig_num = Int32(tsigNum)
                transportBuf.pointee.time_sig_den = Int32(tsigDen)
                transportBuf.pointee.position_beats = beat
                transportBuf.pointee.bar_start_beats = downbeat
                transportBuf.pointee.valid |=
                    Int32(MOOSE_AU_TRANSPORT_VALID_ANY)
                    | Int32(MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO)
                    | Int32(MOOSE_AU_TRANSPORT_VALID_MUSICAL_TIME)
            }
        }
        if let state = transportState {
            var flags = AUHostTransportStateFlags(rawValue: 0)
            var samplePos: Double = 0
            var cycleStart: Double = 0
            var cycleEnd: Double = 0
            if state(&flags, &samplePos, &cycleStart, &cycleEnd) {
                transportBuf.pointee.playing =
                    flags.contains(.moving) ? 1 : 0
                transportBuf.pointee.recording =
                    flags.contains(.recording) ? 1 : 0
                transportBuf.pointee.loop_active =
                    flags.contains(.cycling) ? 1 : 0
                transportBuf.pointee.position_samples = samplePos
                transportBuf.pointee.loop_start_beats = cycleStart
                transportBuf.pointee.loop_end_beats = cycleEnd
                var stateValid =
                    Int32(MOOSE_AU_TRANSPORT_VALID_ANY)
                    | Int32(MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE)
                    | Int32(MOOSE_AU_TRANSPORT_HAS_RECORDING)
                if flags.contains(.changed) {
                    stateValid |= Int32(MOOSE_AU_TRANSPORT_STATE_CHANGED)
                }
                transportBuf.pointee.valid |= stateValid
            }
        }
        if (transportBuf.pointee.valid & Int32(MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE)) == 0 {
            let ts = timestamp.pointee
            if (ts.mFlags.rawValue &
                AudioTimeStampFlags.sampleTimeValid.rawValue) != 0 {
                transportBuf.pointee.position_samples = ts.mSampleTime
                transportBuf.pointee.valid |=
                    Int32(MOOSE_AU_TRANSPORT_VALID_ANY)
                    | Int32(MOOSE_AU_TRANSPORT_VALID_SAMPLE_TIME)
            }
        }

        guard mooseAbiTailVersion(cb) >= 14,
              let processNative = cb.pointee.process_native_v13,
              let beginOutput = cb.pointee.begin_output_events_v14,
              let nextOutput = cb.pointee.next_output_event,
              let finishOutput = cb.pointee.finish_output_events,
              let commitOutputParams = cb.pointee.commit_output_params else {
            return kAudio_ParamError
        }
        if nativeOverflow != 0 || paramOverflow != 0 {
            return kAudioUnitErr_MIDIOutputBufferFull
        }
        let processResult = processNative(
            ctx, inPtrs, outPtrs, actualIn + UInt32(scActual), actualOut,
            (mainInputEnabled ? 1 : 0) | (sidechainEnabled ? 2 : 0),
            (hasAudioOutput && mainOutputEnabled) ? 1 : 0,
            frameCount, nativeBuf, numNative, nativeOverflow,
            paramBuf, numParam, paramOverflow, transportBuf)
        if processResult != UInt32(AU_PROCESS_OK) {
            finishOutput(ctx, UInt32(AU_OUTPUT_INVALID))
            if processResult == UInt32(AU_PROCESS_QUEUE_FULL) {
                return kAudioUnitErr_MIDIOutputBufferFull
            }
            return kAudio_ParamError
        }

        var outputStatus = UInt32(AU_OUTPUT_EMITTED)
        defer { finishOutput(ctx, outputStatus) }

        var carrierMask: UInt32 = midiOutputBlock == nil ? 0 : UInt32(AU_NATIVE_CARRIER_BYTES)
        if #available(macOS 12.0, iOS 15.0, *), midiOutputListBlock != nil {
            carrierMask |= UInt32(AU_NATIVE_CARRIER_UMP)
        }
        beginOutput(ctx, carrierMask, frameCount, midiOutputProtocol,
                    maxAbsoluteOffset, 1)
        while true {
            var out = AuNativeEvent()
            let result = nextOutput(ctx, &out)
            if result == UInt32(AU_OUTPUT_END) { break }
            if result == UInt32(AU_OUTPUT_UNSUPPORTED) {
                outputStatus = UInt32(AU_OUTPUT_UNSUPPORTED)
                // No host MIDI receiver: drop the events (the plugin sees
                // Unsupported) but let the audio render succeed.
                if carrierMask == 0 { break }
                return kAudioUnitErr_FormatNotSupported
            }
            if result == UInt32(AU_OUTPUT_INVALID) {
                outputStatus = UInt32(AU_OUTPUT_INVALID)
                return kAudio_ParamError
            }
            if result == UInt32(AU_OUTPUT_QUEUE_FULL) {
                outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
                return kAudioUnitErr_MIDIOutputBufferFull
            }
            guard result == UInt32(AU_OUTPUT_EMITTED),
                  out.sample_offset < frameCount,
                  out.port <= UInt16(UInt8.max) else {
                outputStatus = UInt32(AU_OUTPUT_INVALID)
                return kAudio_ParamError
            }

            let (absoluteTime, timeOverflow) =
                bufStart.addingReportingOverflow(Int64(out.sample_offset))
            guard !timeOverflow else {
                outputStatus = UInt32(AU_OUTPUT_INVALID)
                return kAudio_ParamError
            }
            let eventTime = AUEventSampleTime(absoluteTime)
            let cable = UInt8(out.port)
            if out.kind == UInt8(AU_NATIVE_EVENT_MIDI1), let outputBlock = midiOutputBlock {
                guard out.data_len > 0, out.data_len <= 3 else {
                    outputStatus = UInt32(AU_OUTPUT_INVALID)
                    return kAudio_ParamError
                }
                let status: OSStatus = withUnsafeBytes(of: out.midi) { raw in
                    outputBlock(eventTime, cable, Int(out.data_len),
                                raw.baseAddress!.assumingMemoryBound(to: UInt8.self))
                }
                if status != noErr {
                    outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
                    return status
                }
            } else if out.kind == UInt8(AU_NATIVE_EVENT_SYSEX), let outputBlock = midiOutputBlock {
                guard let bytes = out.sysex else {
                    outputStatus = UInt32(AU_OUTPUT_INVALID)
                    return kAudio_ParamError
                }
                let payloadLen = Int(out.data_len)
                guard payloadLen <= sysexOutScratchCap - 2 else {
                    outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
                    return kAudioUnitErr_MIDIOutputBufferFull
                }
                sysexOutScratch[0] = 0xF0
                sysexOutScratch.advanced(by: 1).update(from: bytes, count: payloadLen)
                sysexOutScratch[payloadLen + 1] = 0xF7
                let status = outputBlock(
                    eventTime, cable, payloadLen + 2, UnsafePointer(sysexOutScratch))
                if status != noErr {
                    outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
                    return status
                }
            } else if out.kind == UInt8(AU_NATIVE_EVENT_UMP) {
                guard #available(macOS 12.0, iOS 15.0, *),
                      let listBlock = midiOutputListBlock as? AUMIDIEventListBlock else {
                    outputStatus = UInt32(AU_OUTPUT_UNSUPPORTED)
                    return kAudioUnitErr_FormatNotSupported
                }
                // Preserve the source list protocol. Apple's AU boundary
                // converts translatable messages to hostMIDIProtocol.
                let protocolID: MIDIProtocolID
                if out.protocol == 1 {
                    protocolID = ._1_0
                } else if out.protocol == 2 {
                    protocolID = ._2_0
                } else {
                    outputStatus = UInt32(AU_OUTPUT_INVALID)
                    return kAudio_ParamError
                }
                guard out.data_len > 0, out.data_len <= 4 else {
                    outputStatus = UInt32(AU_OUTPUT_INVALID)
                    return kAudio_ParamError
                }
                let messageType = UInt8((out.words.0 >> 28) & 0xF)
                guard Int(out.data_len) == umpPacketLength(messageType: messageType),
                      midiOutputProtocol == 1 || midiOutputProtocol == 2,
                      umpProtocolAccepts(out.protocol, messageType) else {
                    outputStatus = UInt32(AU_OUTPUT_INVALID)
                    return kAudio_ParamError
                }
                var list = MIDIEventList()
                let packet = MIDIEventListInit(&list, protocolID)
                let added: UnsafeMutablePointer<MIDIEventPacket>? =
                    withUnsafeBytes(of: out.words) { raw in
                        MIDIEventListAdd(
                            &list, MemoryLayout<MIDIEventList>.size, packet, 0,
                            Int(out.data_len),
                            raw.baseAddress!.assumingMemoryBound(to: UInt32.self))
                    }
                guard added != nil else {
                    outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
                    return kAudioUnitErr_MIDIOutputBufferFull
                }
                let status = listBlock(eventTime, cable, &list)
                if status != noErr {
                    outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
                    return status
                }
            } else {
                outputStatus = UInt32(AU_OUTPUT_UNSUPPORTED)
                return kAudio_ParamError
            }
        }
        let paramResult = commitOutputParams(ctx)
        if paramResult == UInt32(AU_OUTPUT_UNSUPPORTED) {
            outputStatus = UInt32(AU_OUTPUT_UNSUPPORTED)
            return kAudioUnitErr_FormatNotSupported
        }
        if paramResult == UInt32(AU_OUTPUT_INVALID) {
            outputStatus = UInt32(AU_OUTPUT_INVALID)
            return kAudio_ParamError
        }
        if paramResult == UInt32(AU_OUTPUT_QUEUE_FULL) {
            outputStatus = UInt32(AU_OUTPUT_QUEUE_FULL)
            return kAudioUnitErr_MIDIOutputBufferFull
        }
        guard paramResult == UInt32(AU_OUTPUT_END)
                || paramResult == UInt32(AU_OUTPUT_EMITTED) else {
            outputStatus = UInt32(AU_OUTPUT_INVALID)
            return kAudio_ParamError
        }
        return noErr
    }

    override var internalRenderBlock: AUInternalRenderBlock {
        let ctx = rustCtx!
        let cb = g_callbacks!
        // Widths from the NEGOTIATED bus formats, not the descriptor's first
        // layout: a multi-layout plugin the host ran narrower (or wider)
        // than layout 0 must stage its main input at the width actually set
        // on bus 0. Using the descriptor width here would build a pull ABL
        // wider than the bus - a stale/dropped channel, or a failed pull -
        // and pick the wrong in-place vs separate-staging branch. Fall back
        // to the descriptor when a direction has no bus (an instrument's
        // input).
        let numIn = _inputBusArray.count > 0
            ? UInt32(_inputBusArray[0].format.channelCount)
            : (g_descriptor?.pointee.num_inputs ?? 0)
        let numOut = _outputBusArray.count > 0
            ? UInt32(_outputBusArray[0].format.channelCount)
            : (g_descriptor?.pointee.num_outputs ?? 2)
        let hasAudioOutput = (g_descriptor?.pointee.num_outputs ?? 0) > 0
        let scCh = _inputBusArray.count > 1
            ? Int(g_descriptor?.pointee.sidechain_in_channels ?? 0) : 0
        let bypassParamID = g_descriptor?.pointee.bypass_param_id ?? UInt32.max
        let shimBypass = _shimBypass
        // AUAudioUnitBus.isEnabled is the format's connection/activation
        // contract. Snapshot it while the host builds the render graph; the
        // realtime block must not query Objective-C state.
        let mainInputEnabled = _inputBusArray.count > 0 && _inputBusArray[0].isEnabled
        let sidechainEnabled = _inputBusArray.count > 1 && _inputBusArray[1].isEnabled
        let mainOutputEnabled = _outputBusArray.count > 0 && _outputBusArray[0].isEnabled
        // Bind scratch and frame-count rejection to the authoritative max
        // captured in allocateRenderResources (`_maxFrames`) once allocated,
        // or `maximumFramesToRender` if fetched earlier. Rejecting frameCount
        // past `maxFrames` keeps Swift and Rust's pre-allocated block cap in
        // lockstep instead of letting oversized blocks reach Rust.
        let maxFrames = renderResourcesAllocated ? _maxFrames : self.maximumFramesToRender
        let scMaxFrames = max(Int(maxFrames), 1)
        // Tie all unmanaged scratch allocations to this returned block's
        // lifetime so releasing the block frees them and reallocating render
        // resources never invalidates an earlier retained block.
        let scratch = MooseAuRenderScratch(
            numIn: Int(numIn),
            numOut: Int(numOut),
            hasAudioOutput: hasAudioOutput,
            scCh: scCh,
            scMaxFrames: scMaxFrames)

        // Snapshot the host blocks at render-graph compile time. AU v3
        // guarantees these are realtime-safe to call from the render
        // block; hosts may set them post-initialization, so this copy
        // will be nil for plugins instantiated outside a musical context.
        let musicalContext = self.musicalContextBlock
        let transportState = self.transportStateBlock
        let midiOutputBlock = self.midiOutputEventBlock
        // The UMP output block (MIDI 2.0), captured type-erased so the
        // deployment target can stay below macOS 12 / iOS 15. `render`
        // casts it back under an availability check.
        let midiOutputListBlock: Any?
        let midiOutputProtocol: UInt32
        if #available(macOS 12.0, iOS 15.0, *) {
            midiOutputListBlock = self.midiOutputEventListBlock
            midiOutputProtocol = UInt32(exactly: self.hostMIDIProtocol.rawValue) ?? 0
        } else {
            midiOutputListBlock = nil
            midiOutputProtocol = 0
        }
        return { _, timestamp, frameCount, _, outputData, events, pull in
            return MooseAUAudioUnit.render(
                ctx: ctx, cb: cb, numIn: numIn, numOut: numOut,
                hasAudioOutput: hasAudioOutput,
                timestamp: timestamp, frameCount: frameCount,
                maxFrames: maxFrames,
                outputData: outputData, events: events, pull: pull,
                scratch: scratch,
                scCh: scCh, mainInputEnabled: mainInputEnabled,
                sidechainEnabled: sidechainEnabled,
                mainOutputEnabled: mainOutputEnabled,
                bypassParamID: bypassParamID,
                shimBypass: shimBypass,
                musicalContext: musicalContext,
                transportState: transportState,
                midiOutputBlock: midiOutputBlock,
                midiOutputListBlock: midiOutputListBlock,
                midiOutputProtocol: midiOutputProtocol)
        }
    }

    // MARK: State

    override var fullState: [String: Any]? {
        get {
            var state = super.fullState ?? [:]
            guard let ctx = rustCtx, let cb = g_callbacks else { return state }
            var data: UnsafeMutablePointer<UInt8>? = nil
            var len: UInt32 = 0
            cb.pointee.state_save(ctx, &data, &len)
            if let data = data, len > 0 {
                state["truce_state"] = Data(bytes: data, count: Int(len))
                cb.pointee.state_free(data, len)
            }
            return state
        }
        set {
            super.fullState = newValue
            guard let ctx = rustCtx, let cb = g_callbacks else { return }
            if let blob = newValue?["truce_state"] as? Data {
                guard blob.count <= Int(UInt32.max) else { return }
                let accepted = blob.withUnsafeBytes { ptr in
                    cb.pointee.state_load(ctx, ptr.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(blob.count))
                }
                guard accepted != 0 else { return }
                syncParameterTreeFromRust()
                return
            }
            // No moose entry: a pre-moose build stored its state under
            // its own dictionary key. Probe the keys declared in
            // moose.toml's [plugin.legacy_state] (first present +
            // accepted wins) so the plugin's migrate_state hook can
            // translate the old session. These callbacks live at the
            // struct tail (AU ABI version 1); this appex may be newer
            // than the plugin binary, so gate on the reported version
            // before reading them.
            guard mooseAbiTailVersion(cb) >= 1,
                  let dict = newValue,
                  let keyCount = cb.pointee.legacy_state_key_count,
                  let keyAt = cb.pointee.legacy_state_key_at,
                  let loadForeign = cb.pointee.state_load_foreign else { return }
            for i in 0..<keyCount(ctx) {
                guard let cKey = keyAt(ctx, i),
                      let blob = dict[String(cString: cKey)] as? Data else { continue }
                let accepted = blob.withUnsafeBytes { ptr in
                    loadForeign(ctx, cKey, ptr.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(blob.count))
                }
                if accepted != 0 {
                    syncParameterTreeFromRust()
                    return
                }
            }
        }
    }

    /// Push the Rust side's current parameter values into the AU
    /// parameter tree so host UIs reflect a state / preset load.
    private func syncParameterTreeFromRust() {
        guard let ctx = rustCtx, let cb = g_callbacks,
              let state = currentParameterTree() else { return }
        for param in state.tree.allParameters {
            let rustVal = AUValue(cb.pointee.param_get_value(ctx, UInt32(param.address)))
            setParameterFromRust(param, value: rustVal, originator: state.token, eventType: .value)
        }
    }

    // MARK: Factory presets

    /// Backed by the `.moosepreset` files `cargo moose install`
    /// bundles into the framework's `Resources/Presets/` - the same
    /// library the AU v2 component serves through
    /// `kAudioUnitProperty_FactoryPresets`.
    override var factoryPresets: [AUAudioUnitPreset]? {
        guard let ctx = rustCtx, let cb = g_callbacks else { return nil }
        let n = cb.pointee.factory_preset_count(ctx)
        guard n > 0 else { return nil }
        return (0..<n).map { i in
            let preset = AUAudioUnitPreset()
            preset.number = Int(i)
            if let cName = cb.pointee.factory_preset_name(ctx, i) {
                preset.name = String(cString: cName)
            }
            return preset
        }
    }

    private var _currentPreset: AUAudioUnitPreset?
    override var currentPreset: AUAudioUnitPreset? {
        get { _currentPreset }
        set {
            guard let preset = newValue else {
                _currentPreset = nil
                return
            }
            if preset.number >= 0 {
                // Factory preset - the same apply path session
                // restore takes. A failed load (bad index, missing
                // file) leaves the current preset unchanged.
                guard let ctx = rustCtx, let cb = g_callbacks,
                      cb.pointee.factory_preset_load(ctx, UInt32(preset.number)) != 0
                else { return }
                syncParameterTreeFromRust()
                _currentPreset = preset
            } else {
                // User preset: replay the host-stored document state.
                guard let state = try? presetState(for: preset) else { return }
                fullStateForDocument = state
                _currentPreset = preset
            }
        }
    }

    // Without this the host (Logic / GarageBand) never offers "Save as
    // user preset" and never drives the number < 0 recall branch above,
    // so the implemented user-preset path stays dead. `fullStateForDocument`
    // is what a user preset serializes / restores.
    override var supportsUserPresets: Bool { true }

    // MARK: Capabilities

    override var channelCapabilities: [NSNumber]? {
        guard let d = g_descriptor?.pointee else { return nil }
        // Multiple declared bus_layouts(): one [in, out] pair per layout,
        // flattened, so the host can pick any supported channel config.
        if d.num_layouts > 0, let ins = d.layout_in_channels, let outs = d.layout_out_channels {
            var caps: [NSNumber] = []
            caps.reserveCapacity(Int(d.num_layouts) * 2)
            for i in 0..<Int(d.num_layouts) {
                caps.append(NSNumber(value: ins[i]))
                caps.append(NSNumber(value: outs[i]))
            }
            return caps
        }
        // aumi (MIDI Processor, zero audio I/O): advertise 0 inputs
        // and "any" (-1) outputs - the output bus is a dummy kept
        // alive only so AUv3 can negotiate a sample rate. This
        // `[0, -1]` shape is the AUChannelInfo Apple's framework
        // requires for AU MIDI effects.
        if d.num_inputs == 0 && d.num_outputs == 0 {
            return [0, -1]
        }
        if d.num_inputs == 0 {
            return [0, NSNumber(value: d.num_outputs)]
        }
        return [NSNumber(value: d.num_inputs), NSNumber(value: d.num_outputs)]
    }
    override var isMusicDeviceOrEffect: Bool { true }
    override var canProcessInPlace: Bool { g_descriptor?.pointee.num_inputs ?? 0 > 0 }
    // Report the plugin's latency / release tail so the host aligns
    // delay compensation. Samples come from a cache the framework
    // commits on the main thread; divide by the sample rate for seconds. The
    // `latency_samples` / `tail_samples` callbacks are ABI version 3,
    // so gate on the (magic-validated) reported version - this appex
    // may be newer than the framework binary it binds.
    override var latency: TimeInterval {
        guard let ctx = rustCtx, let cb = g_callbacks,
              mooseAbiTailVersion(cb) >= 3, _sampleRate > 0 else { return 0 }
        return TimeInterval(cb.pointee.latency_samples(ctx)) / _sampleRate
    }
    override var tailTime: TimeInterval {
        guard let ctx = rustCtx, let cb = g_callbacks,
              mooseAbiTailVersion(cb) >= 3, _sampleRate > 0 else { return 0 }
        let tail = cb.pointee.tail_samples(ctx)
        // AU has no infinite-tail marker: UInt32.max samples would make hosts
        // (Logic) render ~25 h of tail on bounce. Same 10 s bound as the v2 shim.
        return tail == UInt32.max ? 10 : TimeInterval(tail) / _sampleRate
    }
    override var shouldBypassEffect: Bool {
        get {
            guard let d = g_descriptor?.pointee else { return false }
            if d.bypass_param_id != UInt32.max {
                guard let ctx = rustCtx, let cb = g_callbacks else { return false }
                return cb.pointee.param_get_value(ctx, d.bypass_param_id) >= 0.5
            }
            if d.num_inputs > 0 {
                return _shimBypass.value
            }
            return false
        }
        set {
            guard let d = g_descriptor?.pointee else { return }
            if d.bypass_param_id != UInt32.max {
                guard let ctx = rustCtx, let cb = g_callbacks else { return }
                let value: Double = newValue ? 1.0 : 0.0
                cb.pointee.param_set_value(ctx, d.bypass_param_id, value)
                if let state = currentParameterTree(),
                   let param = state.tree.parameter(withAddress: AUParameterAddress(d.bypass_param_id)) {
                    setParameterFromRust(param, value: AUValue(value), originator: state.token, eventType: .value)
                }
            } else if d.num_inputs > 0 {
                _shimBypass.value = newValue
            }
        }
    }
}

// MARK: - Factory

// `@objc(AudioUnitFactory)` pins the runtime class name to
// `AudioUnitFactory` (no module prefix) and - critically - forces
// Swift's optimizer to keep the class in `__objc_classlist`.
// Without this, `swiftc -O` strips the class because nothing in
// the module references it directly; NSExtension's runtime lookup
// (via `NSExtensionPrincipalClass`) is invisible to the optimizer
// and the appex launches with no principal class, dying with
// XPC error 4097 (`NSXPCConnectionInvalid`). The matching
// Info.plist key is `<key>NSExtensionPrincipalClass</key>
// <string>AudioUnitFactory</string>` (no `$(PRODUCT_MODULE_NAME).`
// prefix).
@objc(AudioUnitFactory)
class AudioUnitFactory: AUViewController, AUAudioUnitFactory {
    private var auInstance: MooseAUAudioUnit?

    public func createAudioUnit(with componentDescription: AudioComponentDescription) throws -> AUAudioUnit {
        let au = try MooseAUAudioUnit(componentDescription: componentDescription, options: [])
        au.onResizeRequested = { [weak self] w, h in
            guard let self = self, w > 0, h > 0 else { return }
            let next = NSSize(width: CGFloat(w), height: CGFloat(h))
            self.guiPtSize = next
            self.guiContainer?.frame = NSRect(origin: .zero, size: next)
            self.preferredContentSize = next
        }
        auInstance = au
        logger.info("factory createAudioUnit")
        // If the view is already loaded (host called loadView before
        // createAudioUnit), set up the GUI now that we have an instance.
        // Must dispatch to main thread - NSView operations require it.
        if isViewLoaded {
            DispatchQueue.main.async { [weak self] in
                self?.setupGUIIfReady()
            }
        }
        return au
    }

    private var guiSetUp = false
    private var guiContainer: NSView?
    private var guiPtSize: NSSize = .zero
    /// Latch flipped after the host's first `viewDidLayout` pass.
    /// On first layout Logic Pro lays our `view` out at its plug-in
    /// pane size (typically wider than the editor's natural), and
    /// propagating that to `gui_set_size` makes the editor canvas
    /// grow to fill - widgets stay at natural cell positions but
    /// the empty trailing space looks "stretched". Skipping the
    /// first layout keeps the editor at its built natural size on
    /// open; subsequent layouts (genuine user resize) still
    /// propagate.
    private var didInitialLayout = false

    override func loadView() {
        // Query the live instance's editor size when `createAudioUnit` has
        // already run (the normal AUv3 order). If the host calls `loadView`
        // earlier, start with a neutral placeholder and let `setupGUIIfReady`
        // update `view.frame` and `preferredContentSize` once the instance
        // exists — never instantiate a throwaway plugin just to read its size.
        var size = NSSize(width: 200, height: 150) // fallback
        if let ctx = myCtx, let cb = g_callbacks, cb.pointee.gui_has_editor(ctx) != 0 {
            var w: UInt32 = 0, h: UInt32 = 0
            cb.pointee.gui_get_size(ctx, &w, &h)
            if w > 0 && h > 0 {
                // w/h are in logical points - use directly.
                size = NSSize(width: CGFloat(w), height: CGFloat(h))
            }
        }
        let v = NSView(frame: NSRect(origin: .zero, size: size))
        #if os(macOS)
        v.wantsLayer = true
        v.layer?.backgroundColor = CGColor(red: 0.15, green: 0.15, blue: 0.15, alpha: 1)
        // Without an autoresize mask, Logic Pro's bigger plug-in
        // container leaves our view pinned at its initial natural
        // size and `viewDidLayoutSubviews` never fires (our bounds
        // never change). Width / height sizable makes the view
        // follow the host container; `propagateHostResize` then
        // sees `bounds != guiPtSize` and calls `gui_set_size`, and
        // the inner `guiContainer` follows because it inherits the
        // mask too (set on the container in `setupGUIIfReady`).
        v.autoresizingMask = [.width, .height]
        #else
        // UIView always has a backing layer; set the BG directly.
        v.backgroundColor = UIColor(red: 0.15, green: 0.15, blue: 0.15, alpha: 1)
        v.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        #endif
        self.view = v
        self.preferredContentSize = size
        logger.info("loadView: \(size.width)x\(size.height)")
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        logger.info("viewDidLoad: view.frame=\(self.view.frame.width)x\(self.view.frame.height) auInstance=\(self.auInstance != nil)")
        setupGUIIfReady()
    }

    #if os(macOS)
    override func viewWillAppear() {
        super.viewWillAppear()
        logger.info("viewWillAppear: view.frame=\(self.view.frame.width)x\(self.view.frame.height)")
        setupGUIIfReady()
    }
    #else
    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        logger.info("viewWillAppear: view.frame=\(self.view.frame.width)x\(self.view.frame.height)")
        setupGUIIfReady()
    }
    #endif


    /// Rust context for THIS instance's AU (per-instance).
    private var myCtx: UnsafeMutableRawPointer? {
        auInstance?.rustCtx
    }

    private func setupGUIIfReady() {
        logger.info("setupGUIIfReady: guiSetUp=\(self.guiSetUp) auInstance=\(self.auInstance != nil)")
        guard !guiSetUp,
              let ctx = myCtx,
              let cb = g_callbacks,
              cb.pointee.gui_has_editor(ctx) != 0 else { return }

        var w: UInt32 = 0
        var h: UInt32 = 0
        cb.pointee.gui_get_size(ctx, &w, &h)
        guard w > 0, h > 0 else { return }

        // w/h are in logical points - use directly.
        var targetPtSize = NSSize(width: CGFloat(w), height: CGFloat(h))
        logger.info("setupGUI: \(w)x\(h) view=\(self.view.frame.width)x\(self.view.frame.height)")

        let container = NSView(frame: NSRect(origin: .zero, size: targetPtSize))
        guard cb.pointee.gui_open(ctx, Unmanaged.passUnretained(container).toOpaque()) != 0 else {
            logger.error("setupGUI: gui_open failed (\(w)x\(h)); leaving guiSetUp=false for retry")
            return
        }

        // Re-query size after open so any resize requested during `editor.open`
        // survives into `guiPtSize`, `container.frame`, and `preferredContentSize`.
        var openW: UInt32 = 0
        var openH: UInt32 = 0
        cb.pointee.gui_get_size(ctx, &openW, &openH)
        if openW > 0, openH > 0 {
            targetPtSize = NSSize(width: CGFloat(openW), height: CGFloat(openH))
            container.frame = NSRect(origin: .zero, size: targetPtSize)
        }

        guiPtSize = targetPtSize
        for sub in self.view.subviews { sub.removeFromSuperview() }
        #if os(macOS)
        if !didInitialLayout {
            self.view.setFrameSize(guiPtSize)
        }
        #endif
        self.view.addSubview(container)
        guiContainer = container
        self.preferredContentSize = guiPtSize
        guiSetUp = true
        #if os(iOS)
        // Fit the editor to the host's safe-area frame so its responsive
        // layout reflows to the real device viewport.
        fitGUIToSafeArea()
        #else
        // Center the GUI in the host's view (which may be oversized).
        centerGUI()
        #endif
    }

    #if os(macOS)
    override func viewDidDisappear() {
        super.viewDidDisappear()
        teardownGUI()
    }

    override func viewDidLayout() {
        super.viewDidLayout()
        if didInitialLayout {
            propagateHostResize()
        } else {
            didInitialLayout = true
        }
        centerGUI()
    }
    #else
    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        teardownGUI()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        // iOS always fits to the host's safe-area frame - unlike the macOS
        // `didInitialLayout` skip (which avoids Logic stretching the desktop
        // editor on first layout), fitting on the very first layout is the
        // whole point on iOS: the host hands us a pane sized to the device
        // and we reflow into it immediately.
        fitGUIToSafeArea()
    }
    #endif

    /// When the host's container view changes our bounds (drag-
    /// resize), forward to `gui_set_size` so the editor follows.
    /// No-op when the editor opted out of resize - in that case
    /// `centerGUI` keeps the inner container at its original size.
    private func propagateHostResize() {
        guard guiSetUp,
              let ctx = myCtx,
              let cb = g_callbacks,
              cb.pointee.gui_can_resize(ctx) != 0
        else { return }
        let hostW = self.view.bounds.width
        let hostH = self.view.bounds.height
        guard hostW > 0, hostH > 0,
              (hostW, hostH) != (guiPtSize.width, guiPtSize.height)
        else { return }
        let newW = UInt32(max(1, hostW.rounded()))
        let newH = UInt32(max(1, hostH.rounded()))
        cb.pointee.gui_set_size(ctx, newW, newH)
        // Re-query: the editor may have clamped the request against
        // its `min_size` / `max_size` (the built-in `GridLayout`
        // does), so the stored size differs from `(newW, newH)`.
        // Using the requested values for `guiPtSize` makes
        // `centerGUI` mis-position the inner container: when host
        // bounds are *smaller* than the editor's min, the container
        // would be set to host bounds while the editor's actual
        // surface stays at min, leaving its bottom-left at the
        // host's bottom-left and the layout's TOP (GAIN header)
        // clipping off the host's top edge.
        var actW: UInt32 = 0, actH: UInt32 = 0
        cb.pointee.gui_get_size(ctx, &actW, &actH)
        guiPtSize = NSSize(width: CGFloat(max(1, actW)),
                           height: CGFloat(max(1, actH)))
        guiContainer?.frame = NSRect(origin: .zero, size: guiPtSize)
    }

    #if os(iOS)
    /// Fit the editor to the host plug-in pane's safe-area frame. AU v3
    /// hosts (GarageBand, AUM, Logic for iPad) hand us a UIView whose
    /// bounds track their pane; we drive the Rust editor to the safe-area
    /// size via `gui_set_size` and pin the container inside the safe-area
    /// insets so the editor's responsive layout reflows to the real device
    /// viewport instead of sitting at its built portrait size. When the
    /// editor opted out of resize (`gui_can_resize == 0`) we only position
    /// the natural-size container, matching the desktop `centerGUI`.
    private func fitGUIToSafeArea() {
        guard guiSetUp, let container = guiContainer, guiPtSize.width > 0 else { return }
        // `safeAreaLayoutGuide.layoutFrame` excludes the notch /
        // home-indicator insets; fall back to raw bounds before the safe
        // area resolves (it is zero until the view is in a window
        // hierarchy).
        let safeFrame = self.view.safeAreaLayoutGuide.layoutFrame
        let layoutFrame = (safeFrame.width > 0 && safeFrame.height > 0) ? safeFrame : self.view.bounds
        let hostW = layoutFrame.width
        let hostH = layoutFrame.height
        guard hostW > 0, hostH > 0 else { return }

        if let ctx = myCtx, let cb = g_callbacks,
           cb.pointee.gui_can_resize(ctx) != 0,
           (hostW, hostH) != (guiPtSize.width, guiPtSize.height) {
            let reqW = UInt32(max(1, hostW.rounded()))
            let reqH = UInt32(max(1, hostH.rounded()))
            cb.pointee.gui_set_size(ctx, reqW, reqH)
            // Re-query: the Rust side clamps the request against the
            // editor's min / max, so the size it actually adopted may
            // differ from what we asked for. Position the container to the
            // clamped size, not the request.
            var actW: UInt32 = 0, actH: UInt32 = 0
            cb.pointee.gui_get_size(ctx, &actW, &actH)
            guiPtSize = NSSize(width: CGFloat(max(1, actW)),
                               height: CGFloat(max(1, actH)))
            self.preferredContentSize = guiPtSize
        }

        // Center the editor within the safe-area frame (UIKit origin is
        // top-left). A resizable editor that filled the safe area has zero
        // offset; a fixed-size (or min-clamped) editor smaller than the
        // pane sits centered instead of pinned to a corner. `max(0, ...)`
        // keeps the top-left visible when the editor is larger than the
        // pane (better to clip the far edge than the labels).
        let offsetX = max(0, (hostW - guiPtSize.width) / 2)
        let offsetY = max(0, (hostH - guiPtSize.height) / 2)
        container.frame = NSRect(x: layoutFrame.minX + offsetX,
                                 y: layoutFrame.minY + offsetY,
                                 width: guiPtSize.width,
                                 height: guiPtSize.height)
    }
    #endif

    private func teardownGUI() {
        // Close the GUI when the host hides the plugin window.
        // This stops the repaint timer. setupGUIIfReady will
        // re-create the GUI when the window is shown again.
        if guiSetUp, let ctx = myCtx, let cb = g_callbacks {
            cb.pointee.gui_close(ctx)
        }
        guiContainer?.removeFromSuperview()
        guiContainer = nil
        guiSetUp = false
    }

    private func centerGUI() {
        guard let container = guiContainer, guiPtSize.width > 0 else { return }
        let hostW = self.view.bounds.width
        let hostH = self.view.bounds.height
        // Horizontal: center the editor when the host's view is
        // wider; clamp to 0 so the LEFT edge stays visible when the
        // host is narrower (better to clip the right edge than the
        // left where labels sit).
        let x = max(0, (hostW - guiPtSize.width) / 2)
        // Vertical: anchor to the TOP of the host view in unflipped
        // Cocoa coordinates. `(host - gui)` is positive when the
        // editor fits (centers vertically by symmetry) and negative
        // when the editor is taller than the host (e.g. Logic's UI
        // zoom shrinks the host below our editor's `min_size`); in
        // that case `(host - gui)` is negative, so `y` ends up
        // below 0 and the editor's TOP edge sits at the host's TOP
        // edge with the BOTTOM clipping off-screen. Without this,
        // `max(0, ...)` pinned the bottom-left to the host's bottom-
        // left and the GAIN header at the layout's top fell off the
        // top edge of the visible plug-in window.
        #if os(macOS)
        let y = hostH - guiPtSize.height
        #else
        // UIKit uses flipped coords (origin top-left): the natural
        // anchor for "top" is already y = 0, so the `max(0, ...)`
        // clamp keeps the top visible.
        let y = max(0, (hostH - guiPtSize.height) / 2)
        #endif
        container.frame = NSRect(x: x, y: y,
                                 width: guiPtSize.width, height: guiPtSize.height)
    }
}
