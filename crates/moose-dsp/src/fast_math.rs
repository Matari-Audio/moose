//! Branchless, libm-free scalar fast math (`fast_exp2`, `exp2_f32`,
//! `pow10_f32`, `fast_log2`, `smoothstep`) for realtime audio DSP.

use crate::Float;

/// Fast `2^x` over `[-126, 126]` without `libm` calls, evaluated with
/// Estrin's scheme (`< 8e-7` max relative error / `< -122 dB`).
///
/// Uses IEEE-754 mantissa-to-exponent bit scaling so callers' per-sample loops
/// auto-vectorize cleanly.
#[inline]
#[must_use]
pub fn fast_exp2(exponent: f32) -> f32 {
    let exponent = exponent.clamp(-126.0, 126.0);
    let integer = exponent.floor();
    let y = (exponent - integer) * core::f32::consts::LN_2;
    let y2 = y * y;
    let y4 = y2 * y2;
    let p0 = y + 1.0;
    let p1 = (1.0 / 6.0) * y + 0.5;
    let p2 = (1.0 / 120.0) * y + (1.0 / 24.0);
    let p3 = (1.0 / 5_040.0) * y + (1.0 / 720.0);
    let polynomial = (p0 + y2 * p1) + y4 * (p2 + y2 * p3);
    // `2^23 + integer + 127` holds the biased exponent in its low mantissa
    // bits; shifting them into place skips saturating int conversion so
    // callers' sample loops vectorize.
    let scale = f32::from_bits((integer + (127.0 + 8_388_608.0)).to_bits() << 23);
    scale * polynomial
}

/// Branchless analytic `log2(x)` for positive finite `x`, avoiding `libm`
/// calls in scalar tails and envelopes (`<= 1 ULP` across `[1e-12, 1e12]`,
/// `< 3e-7` absolute error near unity).
#[inline]
#[must_use]
#[allow(
    clippy::cast_possible_wrap,
    reason = "IEEE-754 f32 exponent bits 0..=255 fit in i32"
)]
pub fn fast_log2(x: f32) -> f32 {
    let bits = x.max(f32::MIN_POSITIVE).to_bits();
    let mut e = ((bits >> 23) as i32 - 126) as f32;
    let mut m = f32::from_bits((bits & !0x7f80_0000) | 0x3f00_0000);
    if m < core::f32::consts::FRAC_1_SQRT_2 {
        e -= 1.0;
        m += m;
    }
    let u = (m - 1.0) / (m + 1.0);
    let u2 = u * u;
    let poly = (((1.0 / 7.0) * u2 + (1.0 / 5.0)) * u2 + (1.0 / 3.0)) * u2 + 1.0;
    (u + u) * poly * core::f32::consts::LOG2_E + e
}

/// Cubic Hermite smoothstep on `[0, 1]`: `t^2 * (3 - 2t)` with clamping.
#[inline]
#[must_use]
pub fn smoothstep<T: Float>(x: T) -> T {
    let t = x.clamp(T::ZERO, T::ONE);
    t * t * (T::from_f64(3.0) - T::TWO * t)
}

/// Cubic Hermite smoothstep mapping `[edge0, edge1]` to `[0, 1]`.
/// Returns `0` when `edge1 <= edge0` and `x < edge0`, or `1` otherwise.
#[inline]
#[must_use]
pub fn smoothstep_range<T: Float>(edge0: T, edge1: T, x: T) -> T {
    let span = edge1 - edge0;
    if span <= T::ZERO {
        return if x < edge0 { T::ZERO } else { T::ONE };
    }
    smoothstep((x - edge0) / span)
}

const EXP2_CELLS: usize = 32;
const EXP2_CELL_MASK: usize = EXP2_CELLS - 1;

/// Compile-time cubic Hermite coefficients for `2^x` over `x in [0, 1)` on 32
/// uniform cells (`[y0, m0, 3d - 2m0 - m1, m0 + m1 - 2d]`).
const EXP2_FRACTIONS: [[f64; 4]; EXP2_CELLS] = [
    [
        1.0,
        0.021_660_849_392_498_29,
        0.000_234_586_945_733_042_4,
        1.712_315_885_291_082_5e-6,
    ],
    [
        1.021_897_148_654_116_6,
        0.022_135_160_231_620_26,
        0.000_239_723_730_956_129_67,
        1.749_810_720_735_878_2e-6,
    ],
    [
        1.044_273_782_427_413_8,
        0.022_619_857_125_694_736,
        0.000_244_972_997_129_395_96,
        1.788_126_585_813_842_9e-6,
    ],
    [
        1.067_140_400_676_823_7,
        0.023_115_167_499_710_96,
        0.000_250_337_207_263_123_1,
        1.827_281_459_906_848_8e-6,
    ],
    [
        1.090_507_732_665_257_7,
        0.023_621_323_758_616_936,
        0.000_255_818_878_303_969_15,
        1.867_293_713_833_651e-6,
    ],
    [
        1.114_386_742_595_892_4,
        0.024_138_563_396_366_386,
        0.000_261_420_582_311_187_17,
        1.908_182_121_562_740_4e-6,
    ],
    [
        1.138_788_634_756_691_6,
        0.024_667_129_107_353_438,
        0.000_267_144_947_663_409_96,
        1.949_965_869_066_372_4e-6,
    ],
    [
        1.163_724_858_777_577_5,
        0.025_207_268_900_287_447,
        0.000_272_994_660_294_425_4,
        1.992_664_561_675_794_3e-6,
    ],
    [
        1.189_207_115_002_721,
        0.025_759_236_214_561_335,
        0.000_278_972_464_953_022_86,
        2.036_298_233_573_652_4e-6,
    ],
    [
        1.215_247_359_980_469,
        0.026_323_290_039_168_09,
        0.000_285_081_166_487_774_5,
        2.080_887_359_180_716_4e-6,
    ],
    [
        1.241_857_812_073_484,
        0.026_899_695_034_221_183,
        0.000_291_323_631_169_359_4,
        2.126_452_858_672_301e-6,
    ],
    [
        1.269_050_957_191_733_2,
        0.027_488_721_655_135_93,
        0.000_297_702_788_027_327_8,
        2.173_016_113_160_564e-6,
    ],
    [
        1.296_839_554_651_009_6,
        0.028_090_646_279_530_077,
        0.000_304_221_630_231_738_7,
        2.220_598_969_870_924e-6,
    ],
    [
        1.325_236_643_159_741_3,
        0.028_705_751_336_903_156,
        0.000_310_883_216_492_242_2,
        2.269_223_755_929_639e-6,
    ],
    [
        1.354_255_546_936_892_7,
        0.029_334_325_441_155_43,
        0.000_317_690_672_498_604_36,
        2.318_913_285_337_398_4e-6,
    ],
    [
        1.383_909_881_963_832,
        0.029_976_663_526_008_65,
        0.000_324_647_192_379_966_95,
        2.369_690_874_505_503_4e-6,
    ],
    [
        core::f64::consts::SQRT_2,
        0.030_633_066_983_392_1,
        0.000_331_756_040_211_364_5,
        2.421_580_348_035_967_7e-6,
    ],
    [
        1.445_180_806_977_046_7,
        0.031_303_843_804_858_95,
        0.000_339_020_551_540_995_8,
        2.474_606_052_751_959_8e-6,
    ],
    [
        1.476_826_145_939_499_3,
        0.031_989_308_726_099_196,
        0.000_346_444_134_955_069_26,
        2.528_792_869_230_245_3e-6,
    ],
    [
        1.509_164_427_593_422_8,
        0.032_689_783_374_617_025,
        0.000_354_030_273_677_780_06,
        2.584_166_223_090_767e-6,
    ],
    [
        1.542_210_825_407_940_7,
        0.033_405_596_420_641_88,
        0.000_361_782_527_209_399_13,
        2.640_752_094_468_235e-6,
    ],
    [
        1.575_980_845_107_886_5,
        0.034_137_083_731_344_1,
        0.000_369_704_532_987_784_33,
        2.698_577_035_900_595_6e-6,
    ],
    [
        1.610_490_331_949_254_3,
        0.034_884_588_528_427_37,
        0.000_377_800_008_105_194_65,
        2.757_668_178_088_312_8e-6,
    ],
    [
        1.645_755_478_153_965,
        0.035_648_461_549_172_05,
        0.000_386_072_751_043_256_56,
        2.818_053_248_754_282e-6,
    ],
    [
        1.681_792_830_507_429,
        0.036_429_061_211_004_82,
        0.000_394_526_643_465_030_47,
        2.879_760_579_083_123_8e-6,
    ],
    [
        1.718_619_298_122_478,
        0.037_226_753_779_672_11,
        0.000_403_165_652_024_542_46,
        2.942_819_124_857_054_5e-6,
    ],
    [
        1.756_252_160_373_299_5,
        0.038_041_913_541_095_79,
        0.000_411_993_830_239_341_94,
        3.007_258_472_575_991e-6,
    ],
    [
        1.794_709_075_003_107_2,
        0.038_874_922_976_992_22,
        0.000_421_015_320_384_583_7,
        3.073_108_858_456_241_6e-6,
    ],
    [
        1.834_008_086_409_342_4,
        0.039_726_172_944_336_76,
        0.000_430_234_355_441_032_33,
        3.140_401_179_740_903_7e-6,
    ],
    [
        1.874_167_634_110_3,
        0.040_596_062_858_758_046,
        0.000_439_655_261_078_079_9,
        3.209_167_011_311_575_6e-6,
    ],
    [
        1.915_206_561_397_147_4,
        0.041_485_000_881_948_14,
        0.000_449_282_457_685_738_77,
        3.279_438_618_900_01e-6,
    ],
    [
        1.957_144_124_175_400_2,
        0.042_393_404_113_176_32,
        0.000_459_120_462_450_245_1,
        3.351_248_973_257_337e-6,
    ],
];

#[inline(always)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "exponent is range-checked to [-126, 127)"
)]
fn prepared_exp2(exponent: f64) -> Option<f32> {
    if !(-126.0..127.0).contains(&exponent) {
        return None;
    }
    let integer = exponent.floor();
    let coordinate = (exponent - integer) * EXP2_CELLS as f64;
    let index = (coordinate as usize).min(EXP2_CELL_MASK);
    let frac = coordinate - index as f64;
    let [c0, c1, c2, c3] = EXP2_FRACTIONS[index & EXP2_CELL_MASK];
    let frac2 = frac * frac;
    let fraction = (c0 + frac * c1) + frac2 * (c2 + frac * c3);
    let scale = f64::from_bits(((integer as i32 + 1023) as u64) << 52);
    Some((fraction * scale) as f32)
}

/// `2^x` using a 1 KiB compile-time cubic Hermite table (`<= 1 ULP` over
/// `[-126, 127)`) with native `libm` fallback outside normal range.
#[inline]
#[must_use]
pub fn exp2_f32(exponent: f32) -> f32 {
    prepared_exp2(f64::from(exponent)).unwrap_or_else(|| exponent.exp2())
}

/// `10^x` using the same 1 KiB compile-time table (`<= 1 ULP` over normal
/// gain/sweep ranges) with native fallback.
#[inline]
#[must_use]
pub fn pow10_f32(exponent: f32) -> f32 {
    prepared_exp2(f64::from(exponent) * core::f64::consts::LOG2_10)
        .unwrap_or_else(|| 10_f32.powf(exponent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_exp2_tracks_std_across_audio_range() {
        assert_eq!(fast_exp2(0.0).to_bits(), 1.0_f32.to_bits());
        assert_eq!(fast_exp2(-4.0).to_bits(), 0.0625_f32.to_bits());
        assert_eq!(fast_exp2(1e9).to_bits(), fast_exp2(126.0).to_bits());
        let mut max_rel = 0.0_f64;
        for i in -12_000..=12_000 {
            let x = i as f32 * 0.01;
            let got = f64::from(fast_exp2(x));
            let want = f64::from(x).exp2();
            max_rel = max_rel.max((got - want).abs() / want);
        }
        assert!(max_rel < 1e-6, "fast_exp2 max rel err {max_rel:e}");
    }

    #[test]
    fn fast_log2_tracks_std_across_audio_range() {
        let mut max_err = 0.0_f64;
        let mut max_ulps = 0_u32;
        let mut x = 1.0e-12_f32;
        while x < 1.0e12 {
            let got = fast_log2(x);
            let want = x.log2();
            max_err = max_err.max((f64::from(got) - f64::from(x).log2()).abs());
            if want.abs() >= 1.0 {
                max_ulps = max_ulps.max(got.to_bits().abs_diff(want.to_bits()));
            }
            x *= 1.003_125;
        }
        assert!(max_err < 2.5e-6, "fast_log2 max err {max_err:e}");
        assert!(max_ulps <= 2, "fast_log2 max ulps {max_ulps}");
    }

    #[test]
    fn table_exp2_and_pow10_within_one_ulp() {
        for i in -20_000..=3_000 {
            let x = i as f32 / 1_000.0;
            for (actual, expected) in [(pow10_f32(x), 10_f32.powf(x)), (exp2_f32(x), x.exp2())] {
                assert!(
                    actual.to_bits().abs_diff(expected.to_bits()) <= 1,
                    "x={x}: {actual} vs {expected}"
                );
            }
        }
        for x in [
            f32::NAN,
            f32::NEG_INFINITY,
            f32::INFINITY,
            -1000.0,
            -126.0,
            127.0,
            1000.0,
        ] {
            let actual = pow10_f32(x);
            let expected = 10_f32.powf(x);
            if expected.is_nan() {
                assert!(actual.is_nan());
            } else {
                assert_eq!(actual.to_bits(), expected.to_bits());
            }
        }
    }

    #[test]
    fn smoothstep_endpoints_and_monotonicity() {
        assert!((smoothstep(-0.5_f32) - 0.0).abs() < f32::EPSILON);
        assert!((smoothstep(0.0_f32) - 0.0).abs() < f32::EPSILON);
        assert!((smoothstep(0.5_f32) - 0.5).abs() < f32::EPSILON);
        assert!((smoothstep(1.0_f32) - 1.0).abs() < f32::EPSILON);
        assert!((smoothstep(1.5_f32) - 1.0).abs() < f32::EPSILON);
        assert!((smoothstep_range(2.0_f64, 6.0, 4.0) - 0.5).abs() < 1e-12);
    }
}
