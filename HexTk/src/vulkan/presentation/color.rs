//! Module: hex_toolkit.vulkan.presentation.color
//! Purpose: Pack validated ICC matrix/TRC data for a bounded native GPU final pass.
//! Created: 2026-10-05
//! Architecture: Packs bounded binary32 ICC matrices/curves for the native GPU final pass,
//! after working-profile per-layer rasterization. Owns profile identities, not discovery.
//! Reference: https://www.color.org/specifications/ICC.1-2022-05.pdf

use super::PresentationError;
use crate::color::{RgbProfile, linear_to_xyz_d50_matrix};
use crate::icc::{
    IccCurveView, IccProfile, MAX_ICC_CURVE_SAMPLES, parametric_value, validate_parametric,
};
use crate::identity::OwnerId;

const CHANNELS: usize = 3;
const MATRIX_WORDS: usize = CHANNELS * CHANNELS;
const WORKING_PROFILES: usize = 2;
const CURVE_WORDS: usize = 14;
const CURVE_PREFIX: usize = WORKING_PROFILES * MATRIX_WORDS;
const HEADER_WORDS: usize = CURVE_PREFIX + CHANNELS * CURVE_WORDS;
const WORD_BYTES: usize = std::mem::size_of::<u32>();
const MAX_MATRIX_COMPONENT: f64 = 65_536.0;
const MAX_PARAMETRIC_COMPONENT: f64 = 64.0;
const MAX_GAMMA: f32 = 16.0;
const CURVE_LINEAR: u32 = 0;
const CURVE_GAMMA: u32 = 1;
const CURVE_SAMPLED: u32 = 2;
const CURVE_PARAMETRIC: u32 = 3;
const PARAMETRIC_INVERSE_STEPS: u64 = 32;
const ANALYTIC_INVERSE_WORK: u64 = 1;
const ANALYTIC_GAMMA_MIN: f64 = 0.25;
const ANALYTIC_GAMMA_MAX: f64 = 8.0;
const ANALYTIC_SLOPE_MIN: f64 = 0.0625;
const ANALYTIC_SLOPE_MAX: f64 = 16.0;
const ANALYTIC_BASE_OFFSET_MAX: f64 = 16.0;
const ANALYTIC_TRANSFER_OFFSET_MAX: f64 = 1.0;
const ANALYTIC_JOIN_GAP_MAX: f64 = 0.00001;
const SAMPLED_SEARCH_STEPS: u64 = 13;
const PARAMETRIC_JOIN_LEFT_WORD: usize = 1;
const PARAMETRIC_JOIN_RIGHT_WORD: usize = 2;
const PARAMETRIC_POLICY_WORD: usize = 11;
const PARAMETRIC_ANALYTIC_POLICY: u32 = 1;
const PARAMETER_WORD: usize = 4;
const CURVE_LOWER_WORD: usize = 12;
const CURVE_UPPER_WORD: usize = 13;

/// Maximum packed immutable ICC payload per native compute cache, excluding alignment padding; each
/// flight, blocking and export cache may hold its own GPU copy.
pub const MAX_NATIVE_ICC_STORAGE_BYTES: usize =
    (HEADER_WORDS + CHANNELS * MAX_ICC_CURVE_SAMPLES) * WORD_BYTES;
/// Conservative sum of final-pass power evaluations/search steps: analytic inversion at most one,
/// bisection at most 32. Other per-pixel work is outside this admission bound.
pub const MAX_NATIVE_ICC_CURVE_WORK: u64 = 128 * 1024 * 1024;

/// Exact local immutable ICC output identity; bytes are never inferred from a
/// filename, monitor or matching version. Each explicit prepared output gets a new ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeIccProfileId(OwnerId);

/// Validated shader-supported inverse tone-curve representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeIccCurve {
    Linear,
    /// Positive exponent no larger than sixteen.
    Gamma,
    /// Monotone linear interpolation with first-exact plateau inversion.
    Sampled {
        samples: usize,
    },
    /// ICC parametric function one through four; Analytic is the closed-form policy, false uses
    /// bounded binary32 bisection. Neither promises byte equivalence to the CPU inverse.
    Parametric {
        /// ICC parametric function one through four.
        function: u8,
        /// Whether immutable host admission chose the closed-form shader inverse.
        analytic: bool,
    },
}

/// Plain retained native output metadata, without display or pixel accuracy proof.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeIccOutputInfo {
    pub id: NativeIccProfileId,
    pub version_major: u8,
    pub curves: [NativeIccCurve; CHANNELS],
    /// Complete immutable matrix/curve/sample payload, bounded by the public cap.
    pub storage_bytes: usize,
    /// Scalars changed by binary64-to-binary32 packing, including two combined
    /// matrices, parameters, samples, curve endpoint ranges and analytic joins.
    pub quantized_components: usize,
    /// Conservative final-pass channel work per pixel; multiply by pixel count
    /// to compare with MAX_NATIVE_ICC_CURVE_WORK before any frame acquisition.
    pub curve_work_per_pixel: u64,
}

pub(in crate::vulkan) struct PackedIccOutput {
    pub info: NativeIccOutputInfo,
    pub words: Vec<u32>,
}

impl PackedIccOutput {
    pub(in crate::vulkan) fn prepare(profile: &IccProfile) -> Result<Self, PresentationError> {
        let view = profile.matrix_trc_view();
        let sample_words: usize = view
            .curves
            .iter()
            .map(|curve| match curve {
                IccCurveView::Sampled(samples) => samples.len(),
                _ => 0,
            })
            .sum();
        let length = HEADER_WORDS + sample_words;
        let storage_bytes = length * WORD_BYTES;
        if storage_bytes > MAX_NATIVE_ICC_STORAGE_BYTES {
            return Err(PresentationError::Capacity("native ICC profile storage"));
        }
        let mut words = Vec::with_capacity(length);
        words.resize(HEADER_WORDS, 0);
        let mut quantized = 0usize;
        for (profile_index, working) in [RgbProfile::Srgb, RgbProfile::DisplayP3]
            .into_iter()
            .enumerate()
        {
            let to_xyz = linear_to_xyz_d50_matrix(working);
            for row in 0..CHANNELS {
                for column in 0..CHANNELS {
                    let coefficient: f64 = (0..CHANNELS)
                        .map(|index| view.from_xyz[row][index] * to_xyz[index][column])
                        .sum();
                    if !coefficient.is_finite() || coefficient.abs() > MAX_MATRIX_COMPONENT {
                        return Err(PresentationError::Unsupported(
                            "native ICC binary32 matrix coefficient range",
                        ));
                    }
                    words[profile_index * MATRIX_WORDS + row * CHANNELS + column] =
                        scalar(coefficient, &mut quantized)?;
                }
            }
        }
        let mut curves = [NativeIccCurve::Linear; CHANNELS];
        let mut curve_work_per_pixel = 0u64;
        for (channel, curve) in view.curves.into_iter().enumerate() {
            let base = CURVE_PREFIX + channel * CURVE_WORDS;
            let (lower, upper, work) = match curve {
                IccCurveView::Linear => {
                    words[base] = CURVE_LINEAR;
                    (0.0, 1.0, 1)
                }
                IccCurveView::Gamma(gamma) => {
                    words[base] = CURVE_GAMMA;
                    let packed = gamma as f32;
                    if !(packed > 0.0 && packed <= MAX_GAMMA) {
                        return Err(PresentationError::Unsupported("native ICC binary32 gamma"));
                    }
                    words[base + PARAMETER_WORD] = scalar(gamma, &mut quantized)?;
                    curves[channel] = NativeIccCurve::Gamma;
                    (0.0, 1.0, 1)
                }
                IccCurveView::Sampled(samples) => {
                    if samples.len() < 2 || samples.len() > MAX_ICC_CURVE_SAMPLES {
                        return Err(PresentationError::Unsupported(
                            "native ICC sampled curve bounds",
                        ));
                    }
                    words[base] = CURVE_SAMPLED;
                    words[base + 1] = words.len() as u32;
                    words[base + 2] = samples.len() as u32;
                    for sample in samples {
                        words.push(scalar(*sample, &mut quantized)?);
                    }
                    curves[channel] = NativeIccCurve::Sampled {
                        samples: samples.len(),
                    };
                    (0.0, 1.0, SAMPLED_SEARCH_STEPS)
                }
                IccCurveView::Parametric { kind, parameters } => {
                    if parameters
                        .iter()
                        .any(|value| !value.is_finite() || value.abs() > MAX_PARAMETRIC_COMPONENT)
                    {
                        return Err(PresentationError::Unsupported(
                            "native ICC parametric coefficient range",
                        ));
                    }
                    let rounded = parameters.map(|value| f64::from(value as f32));
                    validate_parametric(kind, rounded).map_err(PresentationError::Icc)?;
                    words[base] = CURVE_PARAMETRIC;
                    words[base + 3] = kind as u32;
                    for (index, parameter) in parameters.into_iter().enumerate() {
                        words[base + PARAMETER_WORD + index] = scalar(parameter, &mut quantized)?;
                    }
                    let analytic = analytic_join(kind, rounded);
                    if let Some((left, right)) = analytic {
                        words[base + PARAMETRIC_POLICY_WORD] = PARAMETRIC_ANALYTIC_POLICY;
                        words[base + PARAMETRIC_JOIN_LEFT_WORD] = scalar(left, &mut quantized)?;
                        words[base + PARAMETRIC_JOIN_RIGHT_WORD] = scalar(right, &mut quantized)?;
                    }
                    curves[channel] = NativeIccCurve::Parametric {
                        function: kind as u8,
                        analytic: analytic.is_some(),
                    };
                    let work = if analytic.is_some() {
                        ANALYTIC_INVERSE_WORK
                    } else {
                        PARAMETRIC_INVERSE_STEPS
                    };
                    (
                        parametric_value(kind, rounded, 0.0),
                        parametric_value(kind, rounded, 1.0),
                        work,
                    )
                }
            };
            words[base + CURVE_LOWER_WORD] = scalar(lower, &mut quantized)?;
            words[base + CURVE_UPPER_WORD] = scalar(upper, &mut quantized)?;
            curve_work_per_pixel += work;
        }
        Ok(Self {
            info: NativeIccOutputInfo {
                id: NativeIccProfileId(OwnerId::new()),
                version_major: profile.version_major(),
                curves,
                storage_bytes,
                quantized_components: quantized,
                curve_work_per_pixel,
            },
            words,
        })
    }
}

// Closed forms need conditioned rounded parameters; degenerate or discontinuous branches use
// bounded search. Thresholds give no global accuracy or performance bound.
fn analytic_join(kind: usize, parameters: [f64; 7]) -> Option<(f64, f64)> {
    let [gamma, a, b, c, d, e, f] = parameters;
    if !(ANALYTIC_GAMMA_MIN..=ANALYTIC_GAMMA_MAX).contains(&gamma)
        || !(ANALYTIC_SLOPE_MIN..=ANALYTIC_SLOPE_MAX).contains(&a)
        || b.abs() > ANALYTIC_BASE_OFFSET_MAX
    {
        return None;
    }
    if kind <= 2 {
        return (kind == 1 || c.abs() <= ANALYTIC_TRANSFER_OFFSET_MAX).then_some((0.0, 0.0));
    }
    if !(ANALYTIC_SLOPE_MIN..=ANALYTIC_SLOPE_MAX).contains(&c)
        || (kind == 4
            && (e.abs() > ANALYTIC_TRANSFER_OFFSET_MAX || f.abs() > ANALYTIC_TRANSFER_OFFSET_MAX))
    {
        return None;
    }
    let left = c * d + if kind == 4 { f } else { 0.0 };
    let right = parametric_value(kind, parameters, d);
    let gap = right - left;
    let representable = |value: f64| {
        let packed = value as f32;
        value.is_finite()
            && packed.is_finite()
            && (value == 0.0 || packed.abs() >= f32::MIN_POSITIVE)
    };
    if !(0.0..=ANALYTIC_JOIN_GAP_MAX).contains(&gap)
        || !representable(left)
        || !representable(right)
    {
        return None;
    }
    Some((left, right))
}

fn scalar(value: f64, quantized: &mut usize) -> Result<u32, PresentationError> {
    let packed = value as f32;
    if !value.is_finite()
        || !packed.is_finite()
        || (value != 0.0 && packed.abs() < f32::MIN_POSITIVE)
    {
        return Err(PresentationError::Unsupported(
            "native ICC finite normal binary32 payload",
        ));
    }
    *quantized += usize::from(value != f64::from(packed));
    Ok(packed.to_bits())
}
