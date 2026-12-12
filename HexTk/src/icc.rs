//! Module: hex_toolkit::icc
//! Purpose: Load bounded RGB matrix/TRC display profiles and transform encoded colors.
//! Created: 2026-10-05
//! Architecture: Safe ICC data parsing maps relative device RGB to D50 PCS. Supported
//! TRCs are identity, gamma, monotone samples and parametric functions 0..4. LUTs,
//! other intents, HDR and profile discovery are unsupported. Validated immutable
//! views feed GPU packing; binary32 admission is separate from the CPU transform.
//! Format reference: https://www.color.org/specifications/ICC.1-2022-05.pdf

use crate::color::{ColorConversion, ProfiledColor, RgbProfile};
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Maximum accepted declared profile and file size.
pub const MAX_ICC_PROFILE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum distinct tag-table entries accepted by this bounded decoder.
pub const MAX_ICC_TAGS: usize = 256;
/// Maximum samples in one monotone tone reproduction curve.
pub const MAX_ICC_CURVE_SAMPLES: usize = 4096;
/// Largest inverse-curve work (per-pixel cost times pixels) one CPU final pass may admit.
pub const MAX_ICC_CPU_INVERSE_WORK: u64 = 128 * 1024 * 1024;

const CHANNELS: usize = 3;
const HEADER_BYTES: usize = 128;
const TAG_COUNT_BYTES: usize = 4;
const TAG_RECORD_BYTES: usize = 12;
const TYPE_HEADER_BYTES: usize = 8;
const FIXED_DENOMINATOR: f64 = 65_536.0;
const GAMMA_DENOMINATOR: f64 = 256.0;
const CURVE_DENOMINATOR: f64 = 65_535.0;
const MAX_GAMMA: f64 = 16.0;
const MATRIX_EPSILON: f64 = 1e-12;
const UNIT_EPSILON: f64 = 1e-9;
const CURVE_ENDPOINT_TOLERANCE: f64 = 0.001;
const PARAMETRIC_INVERSE_STEPS: usize = 48;
const CURVE_RANGE_ENDPOINT_EVALUATIONS: u64 = 2;
const SIMPLE_CURVE_INVERSE_OPERATIONS: u64 = 1;
const PARAMETRIC_INVERSE_ENDPOINT_EVALUATIONS: u64 = 2;
const SAMPLED_SEARCH_EXTRA_COMPARISONS: u64 = 1;
const SAMPLED_INVERSE_INTERPOLATIONS: u64 = 1;
const PARAMETRIC_PARAMETER_COUNTS: [usize; 5] = [1, 3, 4, 5, 7];
const D50_HEADER_TOLERANCE: f64 = 0.001;
const D50: [f64; CHANNELS] = [0.9642, 1.0, 0.8249];
type Matrix = [[f64; CHANNELS]; CHANNELS];

/// Malformed data, unsupported profile semantics or failed bounded loading.
#[derive(Debug)]
pub enum IccError {
    Io(std::io::Error),
    /// Declared or actual data size exceeded policy or disagreed with the header.
    InvalidSize,
    /// Header signature, reserved fields or tag structure was malformed.
    Malformed,
    /// Only ICC v2/v4 RGB display profiles with D50 XYZ PCS are supported.
    UnsupportedProfile,
    /// A required matrix or tone reproduction tag was absent.
    MissingTag([u8; 4]),
    /// A LUT, unsupported curve type or unsupported parametric function was present.
    UnsupportedTransform,
    /// Matrix coefficients were invalid or could not be inverted stably.
    SingularMatrix,
    /// A curve was nonmonotone, outside policy or lacked zero/one endpoints.
    InvalidCurve,
    /// Caller color or XYZ values were nonfinite or outside the accepted domain.
    InvalidColor,
    /// A CPU pass would exceed MAX_ICC_CPU_INVERSE_WORK; required saturates at u64::MAX.
    WorkLimit {
        required: u64,
        limit: u64,
    },
}

impl std::fmt::Display for IccError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ICC profile rejected: {self:?}")
    }
}

impl std::error::Error for IccError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
enum Curve {
    Linear,
    Gamma(f64),
    Sampled(Vec<f64>),
    Parametric { kind: usize, parameters: [f64; 7] },
}

impl Curve {
    fn decode(&self, value: f64) -> f64 {
        match self {
            Self::Linear => value,
            Self::Gamma(gamma) => value.powf(*gamma),
            Self::Sampled(samples) => {
                let position = value * (samples.len() - 1) as f64;
                let left = (position.floor() as usize).min(samples.len() - 1);
                let right = (left + 1).min(samples.len() - 1);
                let fraction = position - left as f64;
                samples[left] + (samples[right] - samples[left]) * fraction
            }
            Self::Parametric { kind, parameters } => parametric_value(*kind, *parameters, value),
        }
    }

    fn encode(&self, value: f64) -> f64 {
        match self {
            Self::Linear => value,
            Self::Gamma(gamma) => value.powf(1.0 / gamma),
            Self::Sampled(samples) => {
                // Lower-bound search chooses the first exact sample on a plateau.
                let right = samples.partition_point(|sample| *sample < value);
                if right == 0 {
                    return 0.0;
                }
                if right >= samples.len() {
                    return 1.0;
                }
                let left = right - 1;
                let span = samples[right] - samples[left];
                let fraction = if span > 0.0 {
                    (value - samples[left]) / span
                } else {
                    0.0
                };
                (left as f64 + fraction) / (samples.len() - 1) as f64
            }
            Self::Parametric { .. } => {
                if value <= self.decode(0.0) {
                    return 0.0;
                }
                if value >= self.decode(1.0) {
                    return 1.0;
                }
                let (mut lower, mut upper) = (0.0, 1.0);
                for _ in 0..PARAMETRIC_INVERSE_STEPS {
                    let middle = (lower + upper) / 2.0;
                    if self.decode(middle) < value {
                        lower = middle;
                    } else {
                        upper = middle;
                    }
                }
                upper
            }
        }
    }
}

/// Immutable RGB matrix/TRC transform in media-relative D50 XYZ PCS (chad not reapplied); LUT
/// profiles are rejected and alpha stays caller-owned. No full ICC conformance or CMM.
#[derive(Clone, Debug)]
pub struct IccProfile {
    version_major: u8,
    to_xyz: Matrix,
    from_xyz: Matrix,
    curves: [Curve; CHANNELS],
}

/// Conservative curve work for one from_pcs_xyz call: endpoint evaluations, inverse
/// evaluations/search comparisons and sampled interpolation. Not a time bound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IccInverseWork {
    pub channels: [u64; CHANNELS],
    pub per_pixel: u64,
}

/// Admitted CPU final-pass work: per_pixel from inverse_work times pixels, within the limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IccInverseWorkAdmission {
    pub pixels: u64,
    pub per_pixel: u64,
    pub total: u64,
}

// Immutable crate-local shader handoff. The native boundary copies validated
// scalar data; these borrowed views cannot mutate or outlive the parsed profile.
pub(crate) enum IccCurveView<'profile> {
    Linear,
    Gamma(f64),
    Sampled(&'profile [f64]),
    Parametric { kind: usize, parameters: [f64; 7] },
}

pub(crate) struct IccMatrixTrcView<'profile> {
    pub from_xyz: [[f64; CHANNELS]; CHANNELS],
    pub curves: [IccCurveView<'profile>; CHANNELS],
}

/// Encoded destination channels and whether device-linear gamut clipping occurred.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IccConversion {
    /// Straight encoded destination RGB in the inclusive unit interval.
    pub channels: [f64; CHANNELS],
    /// At least one device-linear channel lay beyond the unit gamut.
    pub gamut_clipped: bool,
}

impl IccProfile {
    /// Pure cost of the CPU inverse: parametric bounds cover both from_pcs_xyz and encode endpoints
    /// and all bisection steps; sampled search uses a conservative integer bit-length bound.
    pub fn inverse_work(&self) -> IccInverseWork {
        let channels = std::array::from_fn(|index| match &self.curves[index] {
            Curve::Linear | Curve::Gamma(_) => {
                CURVE_RANGE_ENDPOINT_EVALUATIONS + SIMPLE_CURVE_INVERSE_OPERATIONS
            }
            Curve::Sampled(samples) => {
                CURVE_RANGE_ENDPOINT_EVALUATIONS
                    + u64::from(usize::BITS - samples.len().leading_zeros())
                    + SAMPLED_SEARCH_EXTRA_COMPARISONS
                    + SAMPLED_INVERSE_INTERPOLATIONS
            }
            Curve::Parametric { .. } => {
                CURVE_RANGE_ENDPOINT_EVALUATIONS
                    + PARAMETRIC_INVERSE_ENDPOINT_EVALUATIONS
                    + PARAMETRIC_INVERSE_STEPS as u64
            }
        });
        IccInverseWork {
            per_pixel: channels.iter().sum(),
            channels,
        }
    }

    /// Admit a CPU final pass over pixels before any storage or worker exists; pure, so a refusal
    /// changes nothing and the profile stays usable for smaller passes.
    pub fn admit_inverse_work(&self, pixels: u64) -> Result<IccInverseWorkAdmission, IccError> {
        let per_pixel = self.inverse_work().per_pixel;
        let total = per_pixel.saturating_mul(pixels);
        if total > MAX_ICC_CPU_INVERSE_WORK {
            return Err(IccError::WorkLimit {
                required: total,
                limit: MAX_ICC_CPU_INVERSE_WORK,
            });
        }
        Ok(IccInverseWorkAdmission {
            pixels,
            per_pixel,
            total,
        })
    }

    /// Read one bounded file without setting any host display or profile state.
    /// Exact declared-size agreement is required; trailing data is rejected.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, IccError> {
        let file = File::open(path).map_err(IccError::Io)?;
        let mut bytes = Vec::new();
        file.take((MAX_ICC_PROFILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(IccError::Io)?;
        Self::parse(&bytes)
    }

    /// Parse ICC v2/v4 RGB display matrix/TRC data; rejects invalid reserved bytes, offsets,
    /// duplicate signatures and partial overlaps (exact shared tag payloads allowed).
    pub fn parse(bytes: &[u8]) -> Result<Self, IccError> {
        if bytes.len() < HEADER_BYTES + TAG_COUNT_BYTES
            || bytes.len() > MAX_ICC_PROFILE_BYTES
            || read_u32(bytes, 0)? as usize != bytes.len()
        {
            return Err(IccError::InvalidSize);
        }
        if bytes.get(36..40) != Some(b"acsp")
            || bytes[100..HEADER_BYTES].iter().any(|byte| *byte != 0)
        {
            return Err(IccError::Malformed);
        }
        let version_major = bytes[8];
        if !matches!(version_major, 2 | 4)
            || bytes.get(12..16) != Some(b"mntr")
            || bytes.get(16..20) != Some(b"RGB ")
            || bytes.get(20..24) != Some(b"XYZ ")
        {
            return Err(IccError::UnsupportedProfile);
        }
        for (index, white) in D50.iter().enumerate() {
            if (read_fixed(bytes, 68 + index * TAG_COUNT_BYTES)? - white).abs()
                > D50_HEADER_TOLERANCE
            {
                return Err(IccError::UnsupportedProfile);
            }
        }
        let count = read_u32(bytes, HEADER_BYTES)? as usize;
        if count == 0 || count > MAX_ICC_TAGS {
            return Err(IccError::Malformed);
        }
        let table_end = HEADER_BYTES + TAG_COUNT_BYTES + count * TAG_RECORD_BYTES;
        if table_end > bytes.len() {
            return Err(IccError::Malformed);
        }
        let mut tags = Vec::with_capacity(count);
        for index in 0..count {
            let offset = HEADER_BYTES + TAG_COUNT_BYTES + index * TAG_RECORD_BYTES;
            let signature = read_signature(bytes, offset)?;
            let start = read_u32(bytes, offset + TAG_COUNT_BYTES)? as usize;
            let size = read_u32(bytes, offset + TAG_COUNT_BYTES * 2)? as usize;
            let end = start.checked_add(size).ok_or(IccError::Malformed)?;
            if start < table_end
                || start % TAG_COUNT_BYTES != 0
                || size < TYPE_HEADER_BYTES
                || end > bytes.len()
                || tags.iter().any(|tag: &Tag| {
                    tag.signature == signature
                        || (start < tag.end
                            && end > tag.start
                            && (start != tag.start || end != tag.end))
                })
            {
                return Err(IccError::Malformed);
            }
            if matches!(
                &signature,
                b"A2B0"
                    | b"A2B1"
                    | b"A2B2"
                    | b"B2A0"
                    | b"B2A1"
                    | b"B2A2"
                    | b"D2B0"
                    | b"D2B1"
                    | b"D2B2"
                    | b"D2B3"
                    | b"B2D0"
                    | b"B2D1"
                    | b"B2D2"
                    | b"B2D3"
            ) {
                return Err(IccError::UnsupportedTransform);
            }
            tags.push(Tag {
                signature,
                start,
                end,
            });
        }
        let columns = [*b"rXYZ", *b"gXYZ", *b"bXYZ"]
            .map(|signature| parse_xyz(tag_data(bytes, &tags, signature)?));
        let [red, green, blue] = columns;
        let (red, green, blue) = (red?, green?, blue?);
        let to_xyz = std::array::from_fn(|row| [red[row], green[row], blue[row]]);
        let from_xyz = inverse(to_xyz)?;
        // Required display-profile white point remains metadata in this relative
        // transform; it is not applied a second time to already-PCS matrix columns.
        let _media_white = parse_xyz(tag_data(bytes, &tags, *b"wtpt")?)?;
        let curves = [
            parse_curve(tag_data(bytes, &tags, *b"rTRC")?)?,
            parse_curve(tag_data(bytes, &tags, *b"gTRC")?)?,
            parse_curve(tag_data(bytes, &tags, *b"bTRC")?)?,
        ];
        Ok(Self {
            version_major,
            to_xyz,
            from_xyz,
            curves,
        })
    }

    pub const fn version_major(&self) -> u8 {
        self.version_major
    }

    pub(crate) fn matrix_trc_view(&self) -> IccMatrixTrcView<'_> {
        IccMatrixTrcView {
            from_xyz: self.from_xyz,
            curves: std::array::from_fn(|index| match &self.curves[index] {
                Curve::Linear => IccCurveView::Linear,
                Curve::Gamma(gamma) => IccCurveView::Gamma(*gamma),
                Curve::Sampled(samples) => IccCurveView::Sampled(samples),
                Curve::Parametric { kind, parameters } => IccCurveView::Parametric {
                    kind: *kind,
                    parameters: *parameters,
                },
            }),
        }
    }

    /// Decode normalized device RGB to unclipped relative D50 XYZ PCS.
    pub fn to_pcs_xyz(&self, encoded: [f64; CHANNELS]) -> Result<[f64; CHANNELS], IccError> {
        validate_unit(encoded)?;
        Ok(multiply(
            self.to_xyz,
            std::array::from_fn(|index| self.curves[index].decode(encoded[index])),
        ))
    }

    /// Transform finite D50 XYZ to encoded RGB, with explicit linear gamut clipping.
    pub fn from_pcs_xyz(&self, xyz: [f64; CHANNELS]) -> Result<IccConversion, IccError> {
        if xyz.iter().any(|value| !value.is_finite()) {
            return Err(IccError::InvalidColor);
        }
        let linear = multiply(self.from_xyz, xyz);
        if linear.iter().any(|value| !value.is_finite()) {
            return Err(IccError::InvalidColor);
        }
        let ranges: [(f64, f64); CHANNELS] = std::array::from_fn(|index| {
            (
                self.curves[index].decode(0.0),
                self.curves[index].decode(1.0),
            )
        });
        let gamut_clipped = linear.iter().zip(ranges).any(|(value, (lower, upper))| {
            *value < lower - UNIT_EPSILON || *value > upper + UNIT_EPSILON
        });
        let channels = std::array::from_fn(|index| {
            self.curves[index].encode(linear[index].clamp(ranges[index].0, ranges[index].1))
        });
        Ok(IccConversion {
            channels,
            gamut_clipped,
        })
    }

    /// Convert normalized source RGB between two supported matrix/TRC profiles.
    /// Uses media-relative colorimetry; no perceptual or absolute intent is offered.
    pub fn convert_to(
        &self,
        destination: &Self,
        encoded: [f64; CHANNELS],
    ) -> Result<IccConversion, IccError> {
        destination.from_pcs_xyz(self.to_pcs_xyz(encoded)?)
    }

    /// Convert a built-in sRGB/Display P3 color to this device's encoding.
    /// The caller retains the original color's opacity; this transforms RGB only.
    pub fn from_color(&self, color: ProfiledColor) -> Result<IccConversion, IccError> {
        self.from_pcs_xyz(color.to_xyz_d50())
    }

    /// Convert this device's encoded RGB and caller-owned opacity to a built-in profile.
    /// Uses the shared Bradford D50/D65 boundary, with explicit final gamut clipping.
    pub fn to_color(
        &self,
        encoded: [f64; CHANNELS],
        alpha: f64,
        destination: RgbProfile,
    ) -> Result<ColorConversion, IccError> {
        ProfiledColor::from_xyz_d50(self.to_pcs_xyz(encoded)?, alpha, destination)
            .map_err(|_| IccError::InvalidColor)
    }
}

struct Tag {
    signature: [u8; 4],
    start: usize,
    end: usize,
}

fn tag_data<'a>(bytes: &'a [u8], tags: &[Tag], signature: [u8; 4]) -> Result<&'a [u8], IccError> {
    let tag = tags
        .iter()
        .find(|tag| tag.signature == signature)
        .ok_or(IccError::MissingTag(signature))?;
    Ok(&bytes[tag.start..tag.end])
}

fn read_signature(bytes: &[u8], offset: usize) -> Result<[u8; 4], IccError> {
    bytes
        .get(
            offset
                ..offset
                    .checked_add(TAG_COUNT_BYTES)
                    .ok_or(IccError::Malformed)?,
        )
        .ok_or(IccError::Malformed)?
        .try_into()
        .map_err(|_| IccError::Malformed)
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, IccError> {
    Ok(u32::from_be_bytes(read_signature(bytes, offset)?))
}

fn read_fixed(bytes: &[u8], offset: usize) -> Result<f64, IccError> {
    Ok(f64::from(i32::from_be_bytes(read_signature(bytes, offset)?)) / FIXED_DENOMINATOR)
}

fn parse_xyz(bytes: &[u8]) -> Result<[f64; CHANNELS], IccError> {
    if bytes.len() != TYPE_HEADER_BYTES + CHANNELS * TAG_COUNT_BYTES
        || bytes.get(..TAG_COUNT_BYTES) != Some(b"XYZ ")
        || bytes[4..8].iter().any(|byte| *byte != 0)
    {
        return Err(IccError::Malformed);
    }
    Ok([
        read_fixed(bytes, 8)?,
        read_fixed(bytes, 12)?,
        read_fixed(bytes, 16)?,
    ])
}

fn parse_curve(bytes: &[u8]) -> Result<Curve, IccError> {
    if bytes.len() < TAG_RECORD_BYTES || bytes[4..8].iter().any(|byte| *byte != 0) {
        return Err(IccError::Malformed);
    }
    if bytes.get(..4) == Some(b"para") {
        if bytes[10..12] != [0; 2] {
            return Err(IccError::Malformed);
        }
        let kind = usize::from(u16::from_be_bytes([bytes[8], bytes[9]]));
        let count = *PARAMETRIC_PARAMETER_COUNTS
            .get(kind)
            .ok_or(IccError::UnsupportedTransform)?;
        if bytes.len() != TAG_RECORD_BYTES + count * TAG_COUNT_BYTES {
            return Err(IccError::Malformed);
        }
        let mut parameters = [0.0; 7];
        for (index, parameter) in parameters[..count].iter_mut().enumerate() {
            *parameter = read_fixed(bytes, TAG_RECORD_BYTES + index * TAG_COUNT_BYTES)?;
        }
        valid_gamma(parameters[0])?;
        if kind == 0 {
            return Ok(Curve::Gamma(parameters[0]));
        }
        validate_parametric(kind, parameters)?;
        return Ok(Curve::Parametric { kind, parameters });
    }
    if bytes.get(..4) != Some(b"curv") {
        return Err(IccError::UnsupportedTransform);
    }
    let count = read_u32(bytes, 8)? as usize;
    if count > MAX_ICC_CURVE_SAMPLES || bytes.len() != TAG_RECORD_BYTES + count * 2 {
        return Err(IccError::InvalidCurve);
    }
    let read_sample = |index: usize| {
        u16::from_be_bytes([
            bytes[TAG_RECORD_BYTES + index * 2],
            bytes[TAG_RECORD_BYTES + index * 2 + 1],
        ])
    };
    match count {
        0 => Ok(Curve::Linear),
        1 => valid_gamma(f64::from(read_sample(0)) / GAMMA_DENOMINATOR).map(Curve::Gamma),
        _ => {
            let samples: Vec<f64> = (0..count)
                .map(|index| f64::from(read_sample(index)) / CURVE_DENOMINATOR)
                .collect();
            if samples[0] != 0.0
                || samples[count - 1] != 1.0
                || samples.windows(2).any(|pair| pair[1] < pair[0])
            {
                return Err(IccError::InvalidCurve);
            }
            Ok(Curve::Sampled(samples))
        }
    }
}

fn valid_gamma(gamma: f64) -> Result<f64, IccError> {
    if gamma > 0.0 && gamma <= MAX_GAMMA {
        Ok(gamma)
    } else {
        Err(IccError::InvalidCurve)
    }
}

pub(crate) fn parametric_value(kind: usize, parameters: [f64; 7], value: f64) -> f64 {
    let [gamma, a, b, c, d, e, f] = parameters;
    match kind {
        1 if value >= -b / a => (a * value + b).max(0.0).powf(gamma),
        1 => 0.0,
        2 if value >= -b / a => (a * value + b).max(0.0).powf(gamma) + c,
        2 => c,
        3 if value >= d => (a * value + b).max(0.0).powf(gamma),
        3 => c * value,
        4 if value >= d => (a * value + b).max(0.0).powf(gamma) + e,
        4 => c * value + f,
        _ => value.powf(gamma),
    }
}

// GPU export reuses the parser's constraints after binary32 parameter rounding.
// Crate callers supply only the supported parametric function indices 1..=4.
pub(crate) fn validate_parametric(kind: usize, parameters: [f64; 7]) -> Result<(), IccError> {
    if !(1..=4).contains(&kind) {
        return Err(IccError::UnsupportedTransform);
    }
    valid_gamma(parameters[0])?;
    let [gamma, a, b, c, d, e, f] = parameters;
    if a <= 0.0 || (kind >= 3 && (c < 0.0 || !(0.0..=1.0).contains(&d))) {
        return Err(IccError::InvalidCurve);
    }
    let threshold = if kind <= 2 { -b / a } else { d };
    if threshold <= 1.0 {
        let first_high = threshold.max(0.0);
        if a * first_high + b < -UNIT_EPSILON {
            return Err(IccError::InvalidCurve);
        }
    }
    if kind >= 3 {
        let left = c * d + if kind == 4 { f } else { 0.0 };
        let right = (a * d + b).max(0.0).powf(gamma) + if kind == 4 { e } else { 0.0 };
        if !right.is_finite() || right < left {
            return Err(IccError::InvalidCurve);
        }
    }
    let lower = parametric_value(kind, parameters, 0.0);
    let upper = parametric_value(kind, parameters, 1.0);
    if !lower.is_finite()
        || !upper.is_finite()
        || lower > upper
        || lower.abs() > CURVE_ENDPOINT_TOLERANCE
        || (upper - 1.0).abs() > CURVE_ENDPOINT_TOLERANCE
    {
        return Err(IccError::InvalidCurve);
    }
    Ok(())
}

fn validate_unit(values: [f64; CHANNELS]) -> Result<(), IccError> {
    if values
        .iter()
        .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
    {
        Err(IccError::InvalidColor)
    } else {
        Ok(())
    }
}

fn multiply(matrix: Matrix, value: [f64; CHANNELS]) -> [f64; CHANNELS] {
    matrix.map(|row| {
        row.into_iter()
            .zip(value)
            .map(|(coefficient, channel)| coefficient * channel)
            .sum()
    })
}

fn inverse(matrix: Matrix) -> Result<Matrix, IccError> {
    let [[a, b, c], [d, e, f], [g, h, i]] = matrix;
    let determinant = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if !determinant.is_finite() || determinant.abs() <= MATRIX_EPSILON {
        return Err(IccError::SingularMatrix);
    }
    let result = [
        [e * i - f * h, c * h - b * i, b * f - c * e],
        [f * g - d * i, a * i - c * g, c * d - a * f],
        [d * h - e * g, b * g - a * h, a * e - b * d],
    ]
    .map(|row| row.map(|value| value / determinant));
    if result.iter().flatten().any(|value| !value.is_finite()) {
        return Err(IccError::SingularMatrix);
    }
    Ok(result)
}
