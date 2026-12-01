//! CPU tier selection. Detection is cold; the hot path is one relaxed byte
//! load.

use std::sync::Once;
use std::sync::atomic::{AtomicU8, Ordering};

/// The instruction set a kernel runs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Tier {
    /// The build baseline: SSE2 on `x86_64`, NEON on `aarch64`, scalar
    /// elsewhere.
    Baseline = 0,
    /// `x86-64-v2`: SSE4.1 and SSE4.2 (hardware rounding and blends).
    Sse42 = 1,
    /// AVX2 and FMA (both checked).
    Avx2 = 2,
    /// AVX-512 F/VL/DQ/BW plus AVX2 and FMA.
    Avx512 = 3,
}

impl Tier {
    /// Every tier, lowest first.
    pub const ALL: [Self; 4] = [Self::Baseline, Self::Sse42, Self::Avx2, Self::Avx512];

    /// Whether this CPU can run the tier.
    #[must_use]
    pub fn supported(self) -> bool {
        match self {
            Self::Baseline => true,
            #[cfg(target_arch = "x86_64")]
            Self::Sse42 => {
                std::is_x86_feature_detected!("sse4.1") && std::is_x86_feature_detected!("sse4.2")
            }
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => {
                std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma")
            }
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => {
                std::is_x86_feature_detected!("avx512f")
                    && std::is_x86_feature_detected!("avx512vl")
                    && std::is_x86_feature_detected!("avx512dq")
                    && std::is_x86_feature_detected!("avx512bw")
                    && Self::Avx2.supported()
            }
            #[cfg(not(target_arch = "x86_64"))]
            Self::Sse42 | Self::Avx2 | Self::Avx512 => false,
        }
    }

    /// Every tier this CPU supports, including ones below the selected tier.
    /// Use it to qualify each kernel on one machine.
    pub fn available() -> impl Iterator<Item = Self> {
        Self::ALL.into_iter().filter(|tier| tier.supported())
    }

    /// `f32` lanes per vector at this tier.
    #[must_use]
    pub const fn f32_lanes(self) -> usize {
        match self {
            Self::Baseline | Self::Sse42 => 4,
            Self::Avx2 => 8,
            Self::Avx512 => 16,
        }
    }

    /// `f64` lanes per vector at this tier.
    #[must_use]
    pub const fn f64_lanes(self) -> usize {
        self.f32_lanes() / 2
    }

    fn parse(value: &str) -> Option<Self> {
        const NAMES: [(&str, Tier); 14] = [
            ("baseline", Tier::Baseline),
            ("sse", Tier::Baseline),
            ("sse2", Tier::Baseline),
            ("neon", Tier::Baseline),
            ("v2", Tier::Sse42),
            ("sse4.1", Tier::Sse42),
            ("sse4.2", Tier::Sse42),
            ("sse42", Tier::Sse42),
            ("v3", Tier::Avx2),
            ("avx2", Tier::Avx2),
            ("avx2-fma", Tier::Avx2),
            ("v4", Tier::Avx512),
            ("avx512", Tier::Avx512),
            ("avx512f", Tier::Avx512),
        ];
        let value = value.trim();
        NAMES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(value))
            .map(|&(_, tier)| tier)
    }

    const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Baseline),
            1 => Some(Self::Sse42),
            2 => Some(Self::Avx2),
            3 => Some(Self::Avx512),
            _ => None,
        }
    }
}

const UNSET: u8 = u8::MAX;
static INITIALIZE: Once = Once::new();
static SELECTED: AtomicU8 = AtomicU8::new(UNSET);

/// Selects the tier once per process, honouring the `MOOSE_SIMD` ceiling
/// (`baseline`/`sse2`/`neon`, `v2`/`sse4.2`, `v3`/`avx2` or `v4`/`avx512`). An unsupported
/// request falls back to the best supported tier below it, and an explicit
/// `avx512` lifts the Skylake-X throttle cap.
///
/// Call it from plugin construction or `main`, never on the audio thread: it
/// reads the environment and may wait on a [`Once`]. Without it, [`tier`]
/// still detects the CPU on first use, but without the environment cap.
pub fn initialize() {
    INITIALIZE.call_once(|| {
        let requested = std::env::var("MOOSE_SIMD")
            .ok()
            .as_deref()
            .and_then(Tier::parse);
        let selected = choose(requested, auto_ceiling(), Tier::supported);
        SELECTED.store(selected as u8, Ordering::Relaxed);
    });
}

/// The tier kernels run at.
///
/// After the first call this is one relaxed atomic load. The first call
/// without [`initialize`] runs `cpuid` (no allocation, lock, system call or
/// environment access), so it is safe on the audio thread.
#[inline]
#[must_use]
pub fn tier() -> Tier {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(tier) = FORCED.with(std::cell::Cell::get) {
        return tier;
    }
    match Tier::from_u8(SELECTED.load(Ordering::Relaxed)) {
        Some(tier) => tier,
        None => detect(),
    }
}

#[cold]
#[inline(never)]
fn detect() -> Tier {
    let detected = choose(None, auto_ceiling(), Tier::supported);
    // Never overwrite a tier `initialize` has stored.
    match SELECTED.compare_exchange(UNSET, detected as u8, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => detected,
        Err(stored) => Tier::from_u8(stored).unwrap_or(detected),
    }
}

fn choose(requested: Option<Tier>, auto: Tier, supported: impl Fn(Tier) -> bool) -> Tier {
    let ceiling = requested.unwrap_or(auto);
    Tier::ALL
        .into_iter()
        .rev()
        .find(|&tier| tier <= ceiling && supported(tier))
        .unwrap_or(Tier::Baseline)
}

/// The highest tier chosen without `MOOSE_SIMD`. Intel Skylake-X and Cascade
/// Lake (family 6, model `0x55`) drop their clock under 512-bit work, which
/// slows the whole audio thread, so they stop at AVX2. Ice Lake and later
/// Intel cores, and Zen 4/5, keep AVX-512.
fn auto_ceiling() -> Tier {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        #[allow(
            unused_unsafe,
            reason = "__cpuid is unsafe on MSRV 1.92 (safe since 1.94)"
        )]
        // SAFETY: `cpuid` exists on every `x86_64` CPU, and leaves 0 and 1
        // are always valid.
        let (vendor, signature) = unsafe { (__cpuid(0), __cpuid(1).eax) };
        if vendor.ebx == u32::from_le_bytes(*b"Genu")
            && vendor.edx == u32::from_le_bytes(*b"ineI")
            && vendor.ecx == u32::from_le_bytes(*b"ntel")
            && skylake_server(signature)
        {
            return Tier::Avx2;
        }
    }
    Tier::Avx512
}

#[cfg(target_arch = "x86_64")]
fn skylake_server(signature: u32) -> bool {
    let base_family = (signature >> 8) & 0x0f;
    let family = if base_family == 0x0f {
        base_family + ((signature >> 20) & 0xff)
    } else {
        base_family
    };
    let model = if base_family == 0x06 || base_family == 0x0f {
        (((signature >> 16) & 0x0f) << 4) | ((signature >> 4) & 0x0f)
    } else {
        (signature >> 4) & 0x0f
    };
    family == 6 && model == 0x55
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    // Const-initialized `Copy` cell: no lazy init and no destructor.
    static FORCED: std::cell::Cell<Option<Tier>> = const { std::cell::Cell::new(None) };
}

/// Runs `body` with [`tier`] forced to `tier` on this thread only. Nested and
/// panicking calls restore the previous value.
///
/// # Panics
/// If this CPU does not support `tier`.
#[cfg(any(test, feature = "test-support"))]
pub fn with_tier<R>(tier: Tier, body: impl FnOnce() -> R) -> R {
    struct Restore(Option<Tier>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCED.with(|forced| forced.set(self.0));
        }
    }
    assert!(tier.supported(), "{tier:?} is not supported by this CPU");
    let _restore = Restore(FORCED.with(|forced| forced.replace(Some(tier))));
    body()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_supported_and_under_the_ceiling() {
        for mask in 0_u8..8 {
            let supported =
                |tier: Tier| tier == Tier::Baseline || mask & (1 << (tier as u8 - 1)) != 0;
            for cap in Tier::ALL {
                let selected = choose(Some(cap), Tier::Avx512, supported);
                assert!(supported(selected) && selected <= cap);
                assert!(
                    !Tier::ALL
                        .into_iter()
                        .any(|t| t > selected && t <= cap && supported(t)),
                    "a better supported tier was skipped"
                );
            }
            assert!(choose(None, Tier::Avx2, supported) <= Tier::Avx2);
        }
        // An explicit request lifts the automatic cap.
        assert_eq!(
            choose(Some(Tier::Avx512), Tier::Avx2, |_| true),
            Tier::Avx512
        );
    }

    #[test]
    fn names_parse() {
        assert_eq!(Tier::parse("auto"), None);
        assert_eq!(Tier::parse(" V2 "), Some(Tier::Sse42));
        assert_eq!(Tier::parse("sse2"), Some(Tier::Baseline));
        assert_eq!(Tier::parse("neon"), Some(Tier::Baseline));
        assert_eq!(Tier::parse("AVX2"), Some(Tier::Avx2));
        assert_eq!(Tier::parse("avx512"), Some(Tier::Avx512));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn only_skylake_server_is_capped() {
        // Family 6 model 0x55 (Skylake-SP / Cascade Lake), stepping 7.
        assert!(skylake_server(0x0005_0657));
        // Ice Lake-SP (model 0x6a) and Zen 4 (family 0x19).
        assert!(!skylake_server(0x0006_06a6));
        assert!(!skylake_server(0x00a6_0f12));
    }

    #[test]
    fn detected_tier_is_supported_and_stable() {
        let first = tier();
        assert!(first.supported());
        assert_eq!(tier(), first);
        assert!(Tier::available().any(|t| t == first));
    }

    #[test]
    fn forced_tier_is_thread_local_and_restored() {
        let outside = tier();
        for selected in Tier::available() {
            with_tier(selected, || {
                assert_eq!(tier(), selected);
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| assert_eq!(FORCED.with(std::cell::Cell::get), None))
                        .join()
                        .expect("probe thread");
                });
                let caught = std::panic::catch_unwind(|| {
                    with_tier(Tier::Baseline, || panic!("restore"));
                });
                assert!(caught.is_err());
                assert_eq!(tier(), selected);
            });
        }
        assert_eq!(tier(), outside);
    }
}
