//! Module: hex_toolkit::color
//! Purpose: Own GDK RGBA values and profile-tagged sRGB/Display P3 conversion.
//! Created: 2026-10-05
//! Architecture: Shares W3C CSS Color 4 transforms and transfer curves with renderers and
//! ICC D50 conversion; bounded numeric CSS colors feed the same profiled paint path.
//! RGBA semantics follow GTK3.24.52 gdkrgba.c (GTK contributors, LGPL-2.0-or-later).
//! ASCII number spelling follows GLib2.84.4 gstrfuncs.c/gvaluetransform.c (LGPL-2.1-or-later).

use crate::gdk_values::GdkColor;
use crate::surface::{MAX_COLOR_CHANNEL, RgbaPixel};
use std::fmt;

const CHANNEL_COUNT: usize = 3;
const ENCODED_BREAKPOINT: f64 = 0.04045;
const LINEAR_BREAKPOINT: f64 = 0.0031308;
const LINEAR_SLOPE: f64 = 12.92;
const GAMMA_OFFSET: f64 = 0.055;
const GAMMA_SCALE: f64 = 1.055;
const GAMMA_EXPONENT: f64 = 2.4;
const MATRIX_TOLERANCE: f64 = 1e-12;
const PERCENT_COLOR_SCALE: f64 = 100.0;
const RGB_FUNCTION_NAME: &str = "rgb";
const RGBA_FUNCTION_NAME: &str = "rgba";
const GDK_HASH_CHANNEL_SCALE: f64 = u16::MAX as f64;
const GDK_HASH_GREEN_SHIFT: u32 = 11;
const GDK_HASH_BLUE_SHIFT: u32 = 22;
const GDK_HASH_ALPHA_SHIFT: u32 = 6;
const GDK_OPAQUE_STRING_THRESHOLD: f64 = 0.999;
const GDK_ALPHA_SIGNIFICANT_DIGITS: usize = 6;
const ASCII_GENERAL_FIXED_EXPONENT_MIN: i32 = -4;
const ASCII_DOUBLE_SIGNIFICANT_DIGITS: usize = 17;
const HEX_DIGIT_BITS: usize = 4;
const F64_SIGNIFICAND_BITS: usize = f64::MANTISSA_DIGITS as usize;
const F64_FRACTION_BITS: usize = F64_SIGNIFICAND_BITS - 1;
const COLOR_RETAINED_BITS: usize = F64_SIGNIFICAND_BITS + 1;
const F64_NORMAL_EXPONENT_MIN: i64 = f64::MIN_EXP as i64 - 1;
const F64_NORMAL_EXPONENT_MAX: i64 = f64::MAX_EXP as i64 - 1;
const F64_EXPONENT_BIAS: i64 = F64_NORMAL_EXPONENT_MAX;
const F64_SUBNORMAL_EXPONENT: i64 = F64_NORMAL_EXPONENT_MIN - F64_FRACTION_BITS as i64;
const F64_HALF_SUBNORMAL_EXPONENT: i64 = F64_SUBNORMAL_EXPONENT - 1;
const F64_NORMAL_SIGNIFICAND_CARRY: u64 = 1_u64 << F64_SIGNIFICAND_BITS;
const F64_SIGN_SHIFT: u32 = u64::BITS - 1;

type Matrix = [[f64; CHANNEL_COUNT]; CHANNEL_COUNT];
const SRGB_TO_XYZ: Matrix = [
    [506752.0 / 1228815.0, 87881.0 / 245763.0, 12673.0 / 70218.0],
    [87098.0 / 409605.0, 175762.0 / 245763.0, 12673.0 / 175545.0],
    [7918.0 / 409605.0, 87881.0 / 737289.0, 1001167.0 / 1053270.0],
];
const XYZ_TO_SRGB: Matrix = [
    [12831.0 / 3959.0, -329.0 / 214.0, -1974.0 / 3959.0],
    [
        -851781.0 / 878810.0,
        1648619.0 / 878810.0,
        36519.0 / 878810.0,
    ],
    [705.0 / 12673.0, -2585.0 / 12673.0, 705.0 / 667.0],
];
const P3_TO_XYZ: Matrix = [
    [
        608311.0 / 1250200.0,
        189793.0 / 714400.0,
        198249.0 / 1000160.0,
    ],
    [
        35783.0 / 156275.0,
        247089.0 / 357200.0,
        198249.0 / 2500400.0,
    ],
    [0.0, 32229.0 / 714400.0, 5220557.0 / 5000800.0],
];
const XYZ_TO_P3: Matrix = [
    [
        446124.0 / 178915.0,
        -333277.0 / 357830.0,
        -72051.0 / 178915.0,
    ],
    [-14852.0 / 17905.0, 63121.0 / 35810.0, 423.0 / 17905.0],
    [11844.0 / 330415.0, -50337.0 / 660830.0, 316169.0 / 330415.0],
];
// Bradford adaptation matrices from W3C CSS Color 4 conversion equations.
const D65_TO_D50: Matrix = [
    [
        1.0479297925449969,
        0.022946870601609652,
        -0.05019226628920524,
    ],
    [
        0.02962780877005599,
        0.9904344267538799,
        -0.017073799063418826,
    ],
    [
        -0.009243040646204504,
        0.015055191490298152,
        0.7518742814281371,
    ],
];
const D50_TO_D65: Matrix = [
    [0.955473421488075, -0.02309845494876471, 0.06325924320057072],
    [
        -0.0283697093338637,
        1.0099953980813041,
        0.021041441191917323,
    ],
    [
        0.012314014864481998,
        -0.020507649298898964,
        1.330365926242124,
    ],
];

/// Built-in D65 RGB profiles. Both use the sRGB transfer curve.
/// This is explicit profile support, not an arbitrary ICC-file decoder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RgbProfile {
    /// Standard RGB, also the default profile for untagged toolkit colors.
    #[default]
    Srgb,
    /// Display P3 primaries with the sRGB transfer curve and D65 white point.
    DisplayP3,
}

impl RgbProfile {
    fn to_xyz(self) -> Matrix {
        match self {
            Self::Srgb => SRGB_TO_XYZ,
            Self::DisplayP3 => P3_TO_XYZ,
        }
    }

    fn from_xyz(self) -> Matrix {
        match self {
            Self::Srgb => XYZ_TO_SRGB,
            Self::DisplayP3 => XYZ_TO_P3,
        }
    }
}

/// A channel cannot be represented by the requested color operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorError;

impl fmt::Display for ColorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("color input is outside its supported finite range")
    }
}

impl std::error::Error for ColorError {}

/// Numeric color refusal, referring to the original input byte position.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorParseError {
    pub kind: ColorParseErrorKind,
    pub offset: usize,
}

/// Color input failures in RGB/RGBA functions and GDK color names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorParseErrorKind {
    EmbeddedNul,
    Syntax,
    /// Overflow, nonfinite value, underflow or an unsupported numeric range.
    NumberRange,
}

impl fmt::Display for ColorParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "numeric color {:?} at byte {}",
            self.kind, self.offset
        )
    }
}

impl std::error::Error for ColorParseError {}

/// Owned straight encoded RGB and opacity, tagged with its source profile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProfiledColor {
    channels: [f64; CHANNEL_COUNT],
    alpha: f64,
    profile: RgbProfile,
}

/// Straight encoded output with preserved alpha; gamut_clipped records a linear
/// destination channel outside its unit gamut.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorConversion {
    pub color: ProfiledColor,
    /// True when a linear output channel exceeded the destination gamut.
    pub gamut_clipped: bool,
}

/// Untagged GDK3 channels keep exact contents (signed zero, nonfinite); equality is IEEE so NaN is
/// unequal to itself. Hashing and formatting reject undefined upstream inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GdkRgba {
    pub red: f64,
    pub green: f64,
    pub blue: f64,
    pub alpha: f64,
}

impl GdkRgba {
    pub const fn new(red: f64, green: f64, blue: f64, alpha: f64) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    pub fn copy(&self) -> Box<Self> {
        Box::new(*self)
    }

    pub fn free(color: Box<Self>) {
        drop(color);
    }

    pub fn equal(&self, other: &Self) -> bool {
        self == other
    }

    /// Upstream quantizes without clamping and adds with unsigned 32-bit wrap; a channel whose
    /// scaled truncation does not fit u32 is refused.
    pub fn hash(&self) -> Result<u32, ColorError> {
        let quantize = |value: f64| {
            let value = (value * GDK_HASH_CHANNEL_SCALE).trunc();
            if !value.is_finite() || !(0.0..=f64::from(u32::MAX)).contains(&value) {
                return Err(ColorError);
            }
            Ok(value as u32)
        };
        Ok(quantize(self.red)?
            .wrapping_add(quantize(self.green)? << GDK_HASH_GREEN_SHIFT)
            .wrapping_add(quantize(self.blue)? << GDK_HASH_BLUE_SHIFT)
            .wrapping_add(quantize(self.alpha)? >> GDK_HASH_ALPHA_SHIFT))
    }

    /// GTK3 formatting clamps channels, rounds RGB to bytes and omits alpha above 0.999; alpha uses
    /// six-significant-digit notation (ties-even). Precision is intentionally lost.
    pub fn to_string(&self) -> Result<String, ColorError> {
        if [self.red, self.green, self.blue]
            .into_iter()
            .any(f64::is_nan)
        {
            return Err(ColorError);
        }
        let quantize =
            |value: f64| (0.5 + value.clamp(0.0, 1.0) * f64::from(MAX_COLOR_CHANNEL)) as u8;
        let red = quantize(self.red);
        let green = quantize(self.green);
        let blue = quantize(self.blue);
        if self.alpha > GDK_OPAQUE_STRING_THRESHOLD {
            Ok(format!("rgb({red},{green},{blue})"))
        } else {
            // clamp keeps a signed NaN, which formats as nan or -nan.
            let alpha =
                format_ascii_general(self.alpha.clamp(0.0, 1.0), GDK_ALPHA_SIGNIFICANT_DIGITS);
            Ok(format!("rgba({red},{green},{blue},{alpha})"))
        }
    }

    /// Bounded GTK3 syntax: case-sensitive rgb/rgba, decimal/hex numbers, mixed RGB percentages,
    /// X11 names and four hex widths. Tiny inexact inputs follow x86 strtod underflow refusal.
    pub fn parse(input: &str) -> Result<Self, ColorParseError> {
        check_color_input(input)?;
        let has_alpha = if input.starts_with(RGBA_FUNCTION_NAME) {
            true
        } else if input.starts_with(RGB_FUNCTION_NAME) {
            false
        } else {
            let color = GdkColor::parse(input).map_err(|_| ColorParseError {
                kind: ColorParseErrorKind::Syntax,
                offset: 0,
            })?;
            let unit = |channel| f64::from(channel) / GDK_HASH_CHANNEL_SCALE;
            return Ok(Self::new(
                unit(color.red),
                unit(color.green),
                unit(color.blue),
                1.0,
            ));
        };
        let mut parser = ColorFunctionParser {
            input,
            position: if has_alpha {
                RGBA_FUNCTION_NAME.len()
            } else {
                RGB_FUNCTION_NAME.len()
            },
            gdk: true,
        };
        let ([red, green, blue], alpha) = parser.function_body(has_alpha)?;
        Ok(Self::new(red, green, blue, alpha))
    }

    pub fn parse_into(&mut self, input: &str) -> Result<(), ColorParseError> {
        *self = Self::parse(input)?;
        Ok(())
    }

    /// The caller supplies the profile for these untagged encoded channels;
    /// conversion never silently changes profile or clamps malformed values.
    pub fn to_profiled(self, profile: RgbProfile) -> Result<ProfiledColor, ColorError> {
        ProfiledColor::new([self.red, self.green, self.blue], self.alpha, profile)
    }
}

// Fixed notation is shared by RC settings and rich-text value serialization.
// Punctuation is caller-owned; signed NaN is preserved without native printf.
pub(crate) fn ascii_fixed_to_string(
    value: f64,
    precision: usize,
    decimal_separator: &str,
) -> String {
    if value.is_nan() {
        return nan_string(value);
    }
    let number = format!("{value:.precision$}");
    if decimal_separator == "." {
        number
    } else {
        number.replacen('.', decimal_separator, 1)
    }
}

// GLib ascii_dtostr uses %.17g: format once at the required precision, then pick decimal or
// exponent notation from the rounded exponent. Rust rounds ties-even.
pub(crate) fn ascii_double_to_string(value: f64) -> String {
    format_ascii_general(value, ASCII_DOUBLE_SIGNIFICANT_DIGITS)
}

fn nan_string(value: f64) -> String {
    if value.is_sign_negative() {
        "-nan"
    } else {
        "nan"
    }
    .to_owned()
}

fn format_ascii_general(value: f64, significant: usize) -> String {
    if value.is_nan() {
        return nan_string(value);
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .to_owned();
    }
    let scientific = format!("{:.*e}", significant - 1, value);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("Rust exponential notation");
    let exponent: i32 = exponent.parse().expect("Rust decimal exponent");
    let mantissa = if mantissa.contains('.') {
        mantissa.trim_end_matches('0').trim_end_matches('.')
    } else {
        mantissa
    };
    if exponent < ASCII_GENERAL_FIXED_EXPONENT_MIN || exponent >= significant as i32 {
        return format!("{mantissa}e{exponent:+03}");
    }
    let digits: String = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(char::from)
        .collect();
    let mut output = String::new();
    if value.is_sign_negative() {
        output.push('-');
    }
    let decimal_point = exponent + 1;
    if decimal_point <= 0 {
        output.push_str("0.");
        output.push_str(&"0".repeat((-decimal_point) as usize));
        output.push_str(&digits);
    } else if decimal_point as usize >= digits.len() {
        output.push_str(&digits);
        output.push_str(&"0".repeat(decimal_point as usize - digits.len()));
    } else {
        let (integer, fraction) = digits.split_at(decimal_point as usize);
        output.push_str(integer);
        output.push('.');
        output.push_str(fraction);
    }
    output
}

fn check_color_input(input: &str) -> Result<(), ColorParseError> {
    match input.bytes().position(|byte| byte == 0) {
        Some(offset) => Err(ColorParseError {
            kind: ColorParseErrorKind::EmbeddedNul,
            offset,
        }),
        None => Ok(()),
    }
}

impl ProfiledColor {
    /// Parses comma-separated rgb()/rgba() decimals in the explicit source profile; finite
    /// components clamp to the unit range. Numeric CSS3 subset; underflow rejects.
    pub fn parse_rgb_function(input: &str, profile: RgbProfile) -> Result<Self, ColorParseError> {
        check_color_input(input)?;
        let mut parser = ColorFunctionParser {
            input,
            position: 0,
            gdk: false,
        };
        parser.whitespace();
        let remaining = &input[parser.position..];
        let has_alpha = if remaining
            .get(..RGBA_FUNCTION_NAME.len())
            .is_some_and(|name| name.eq_ignore_ascii_case(RGBA_FUNCTION_NAME))
        {
            parser.position += RGBA_FUNCTION_NAME.len();
            true
        } else if remaining
            .get(..RGB_FUNCTION_NAME.len())
            .is_some_and(|name| name.eq_ignore_ascii_case(RGB_FUNCTION_NAME))
        {
            parser.position += RGB_FUNCTION_NAME.len();
            false
        } else {
            return Err(parser.error(ColorParseErrorKind::Syntax));
        };
        let (channels, alpha) = parser.function_body(has_alpha)?;
        Ok(Self {
            channels,
            alpha,
            profile,
        })
    }

    /// Validate finite encoded channels and alpha in the inclusive unit interval.
    pub fn new(
        channels: [f64; CHANNEL_COUNT],
        alpha: f64,
        profile: RgbProfile,
    ) -> Result<Self, ColorError> {
        if channels
            .into_iter()
            .chain([alpha])
            .any(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(ColorError);
        }
        Ok(Self {
            channels,
            alpha,
            profile,
        })
    }

    /// Tag an eight-bit straight pixel without changing its values.
    pub fn from_pixel(pixel: RgbaPixel, profile: RgbProfile) -> Self {
        let unit = |channel| f64::from(channel) / f64::from(MAX_COLOR_CHANNEL);
        Self {
            channels: [unit(pixel.red), unit(pixel.green), unit(pixel.blue)],
            alpha: unit(pixel.alpha),
            profile,
        }
    }

    pub const fn channels(self) -> [f64; CHANNEL_COUNT] {
        self.channels
    }

    pub const fn alpha(self) -> f64 {
        self.alpha
    }

    pub const fn profile(self) -> RgbProfile {
        self.profile
    }

    /// Decode this built-in profile to media-relative D50 XYZ without gamut clipping.
    /// Alpha stays separate. This supplies the PCS boundary for ICC matrix/TRC data.
    pub fn to_xyz_d50(self) -> [f64; CHANNEL_COUNT] {
        let linear = self.linear_in(self.profile);
        let matrix = self.profile.to_xyz();
        multiply(D65_TO_D50, multiply(matrix, linear))
    }

    /// Convert finite media-relative D50 XYZ to one built-in RGB profile.
    /// Clips only at output encoding and preserves finite unit opacity.
    pub fn from_xyz_d50(
        xyz: [f64; CHANNEL_COUNT],
        alpha: f64,
        profile: RgbProfile,
    ) -> Result<ColorConversion, ColorError> {
        if xyz.iter().any(|value| !value.is_finite())
            || !alpha.is_finite()
            || !(0.0..=1.0).contains(&alpha)
        {
            return Err(ColorError);
        }
        let matrix = profile.from_xyz();
        let linear = multiply(matrix, multiply(D50_TO_D65, xyz));
        if linear.iter().any(|value| !value.is_finite()) {
            return Err(ColorError);
        }
        Ok(Self::encode_output(linear, alpha, profile))
    }

    /// Quantize encoded channels and opacity to the nearest eight-bit value.
    pub fn to_pixel(self) -> RgbaPixel {
        let byte = |value: f64| (value * f64::from(MAX_COLOR_CHANNEL)).round() as u8;
        let [red, green, blue] = self.channels.map(byte);
        RgbaPixel::new(red, green, blue, byte(self.alpha))
    }

    /// Convert primaries in linear light, clipping at final output encoding.
    /// Same-profile conversion preserves values exactly. Alpha is unchanged.
    pub fn convert(self, output: RgbProfile) -> ColorConversion {
        if self.profile == output {
            return ColorConversion {
                color: self,
                gamut_clipped: false,
            };
        }
        Self::encode_output(self.linear_in(output), self.alpha, output)
    }

    /// Composites in the output profile's linear light with straight alpha; gamut clipping happens
    /// once after blending. Differs from CpuSurface's encoded integer compositing primitive.
    pub fn source_over(self, destination: Self, output: RgbProfile) -> ColorConversion {
        if self.alpha == 0.0 {
            return destination.convert(output);
        }
        if self.alpha == 1.0 {
            return self.convert(output);
        }
        let destination_weight = destination.alpha * (1.0 - self.alpha);
        let alpha = self.alpha + destination_weight;
        // Normalize before multiplying channels so subnormal opacity does not
        // erase otherwise representable straight color components.
        let source_weight = self.alpha / alpha;
        let target_weight = destination_weight / alpha;
        let source = self.linear_in(output);
        let target = destination.linear_in(output);
        let channels = std::array::from_fn(|index| {
            source[index] * source_weight + target[index] * target_weight
        });
        Self::encode_output(channels, alpha, output)
    }

    fn decode_channel(value: f64) -> f64 {
        if value <= ENCODED_BREAKPOINT {
            value / LINEAR_SLOPE
        } else {
            ((value + GAMMA_OFFSET) / GAMMA_SCALE).powf(GAMMA_EXPONENT)
        }
    }

    // Image filtering revisits the same eight-bit channels for every sample.
    // Tabulate the exact transfer function, leaving higher precision colors alone.
    pub(crate) fn linear_pixel(pixel: RgbaPixel) -> [f64; CHANNEL_COUNT] {
        const LEVELS: usize = u8::MAX as usize + 1;
        static LINEAR: std::sync::LazyLock<[f64; LEVELS]> = std::sync::LazyLock::new(|| {
            std::array::from_fn(|i| ProfiledColor::decode_channel(i as f64 / f64::from(MAX_COLOR_CHANNEL)))
        });
        let table = &*LINEAR;
        [pixel.red, pixel.green, pixel.blue].map(|value| table[usize::from(value)])
    }

    /// Return destination-primary linear RGB without gamut clipping for shader input.
    pub(crate) fn linear_in(self, output: RgbProfile) -> [f64; CHANNEL_COUNT] {
        let linear = self.channels.map(Self::decode_channel);
        if self.profile == output {
            return linear;
        }
        let to_xyz = self.profile.to_xyz();
        let from_xyz = output.from_xyz();
        multiply(from_xyz, multiply(to_xyz, linear))
    }

    pub(crate) fn encode_output(
        linear: [f64; CHANNEL_COUNT],
        alpha: f64,
        profile: RgbProfile,
    ) -> ColorConversion {
        let gamut_clipped = linear
            .iter()
            .any(|value| *value < -MATRIX_TOLERANCE || *value > 1.0 + MATRIX_TOLERANCE);
        let channels = linear.map(|value| {
            let value = value.clamp(0.0, 1.0);
            if value <= LINEAR_BREAKPOINT {
                value * LINEAR_SLOPE
            } else {
                GAMMA_SCALE * value.powf(1.0 / GAMMA_EXPONENT) - GAMMA_OFFSET
            }
            .clamp(0.0, 1.0)
        });
        ColorConversion {
            color: Self {
                channels,
                alpha,
                profile,
            },
            gamut_clipped,
        }
    }
}

/// Keeps the leading binary64 significand plus a guard bit, later nonzero bits go to sticky; no
/// floating accumulation. Range policy follows GTK's ERANGE rejection with nearest-even.
#[derive(Default)]
struct BinaryColorSignificand {
    prefix: u64,
    total_bits: usize,
    sticky: bool,
}

impl BinaryColorSignificand {
    fn push(&mut self, digit: u8) {
        let bits = if self.total_bits == 0 {
            (u8::BITS - digit.leading_zeros()) as usize
        } else {
            HEX_DIGIT_BITS
        };
        let retained = self.total_bits.min(COLOR_RETAINED_BITS);
        let take = bits.min(COLOR_RETAINED_BITS - retained);
        let discarded = bits - take;
        self.prefix = (self.prefix << take) | (u64::from(digit) >> discarded);
        self.sticky |= u64::from(digit) & ((1_u64 << discarded) - 1) != 0;
        self.total_bits += bits;
    }

    fn round_to_bits(&self, bits: usize) -> RoundedColorSignificand {
        if self.total_bits <= bits {
            return RoundedColorSignificand {
                bits: self.prefix << (bits - self.total_bits),
                inexact: false,
            };
        }
        let discarded = self.total_bits.min(COLOR_RETAINED_BITS) - bits;
        let truncated = self.prefix >> discarded;
        let guard = self.prefix & (1_u64 << (discarded - 1)) != 0;
        let sticky = self.sticky || self.prefix & ((1_u64 << (discarded - 1)) - 1) != 0;
        RoundedColorSignificand {
            bits: truncated + u64::from(guard && (sticky || truncated & 1 != 0)),
            inexact: guard || sticky,
        }
    }

    // With reject_range, overflow and inexact tiny results are refused (None) like strtod's
    // ERANGE; otherwise they become infinity or signed zero.
    fn to_f64(
        &self,
        exponent: i32,
        fractional_digits: usize,
        negative: bool,
        reject_range: bool,
    ) -> Option<f64> {
        let mut exponent = i64::from(exponent) - (fractional_digits * HEX_DIGIT_BITS) as i64
            + self.total_bits as i64
            - 1;
        let sign = u64::from(negative) << F64_SIGN_SHIFT;
        let infinity = if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
        if self.total_bits == 0 {
            return Some(f64::from_bits(sign));
        }
        if exponent > F64_NORMAL_EXPONENT_MAX {
            return (!reject_range).then_some(infinity);
        }
        if exponent < F64_HALF_SUBNORMAL_EXPONENT {
            return (!reject_range).then_some(f64::from_bits(sign));
        }
        let normal = self.round_to_bits(F64_SIGNIFICAND_BITS);
        if exponent < F64_NORMAL_EXPONENT_MIN {
            let bits = (exponent - F64_SUBNORMAL_EXPONENT + 1) as usize;
            let subnormal = self.round_to_bits(bits);
            // strtod determines tininess using unbounded-exponent normal
            // precision, not whether the final narrowed bits encode a normal.
            let tiny = exponent != F64_NORMAL_EXPONENT_MIN - 1
                || normal.bits != F64_NORMAL_SIGNIFICAND_CARRY;
            if reject_range && tiny && subnormal.inexact {
                return None;
            }
            // A fraction-width carry already encodes the minimum normal.
            return Some(f64::from_bits(sign | subnormal.bits));
        }
        let mut significand = normal.bits;
        if significand == F64_NORMAL_SIGNIFICAND_CARRY {
            significand >>= 1;
            exponent += 1;
            if exponent > F64_NORMAL_EXPONENT_MAX {
                return (!reject_range).then_some(infinity);
            }
        }
        let biased_exponent = (exponent + F64_EXPONENT_BIAS) as u64;
        let fraction = significand & ((1_u64 << F64_FRACTION_BITS) - 1);
        Some(f64::from_bits(
            sign | (biased_exponent << F64_FRACTION_BITS) | fraction,
        ))
    }
}

struct RoundedColorSignificand {
    bits: u64,
    inexact: bool,
}

fn color_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// GDK syntax separates tokens with spaces and accepts hexadecimal numbers; CSS syntax allows
// any ASCII whitespace and decimal numbers only.
struct ColorFunctionParser<'a> {
    input: &'a str,
    position: usize,
    gdk: bool,
}

impl ColorFunctionParser<'_> {
    fn current(&self) -> Option<u8> {
        self.input.as_bytes().get(self.position).copied()
    }

    fn whitespace(&mut self) {
        while self
            .current()
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.position += 1;
        }
    }

    fn spaces(&mut self) {
        while self.current() == Some(b' ') {
            self.position += 1;
        }
    }

    fn separator_space(&mut self) {
        if self.gdk {
            self.spaces();
        } else {
            self.whitespace();
        }
    }

    fn expect(&mut self, token: u8) -> Result<(), ColorParseError> {
        self.separator_space();
        if self.current() != Some(token) {
            return Err(self.error(ColorParseErrorKind::Syntax));
        }
        self.position += 1;
        Ok(())
    }

    // Parses "(r, g, b[, a])" through end of input; channels may be percentages, and finite
    // values clamp to the unit range.
    fn function_body(
        &mut self,
        has_alpha: bool,
    ) -> Result<([f64; CHANNEL_COUNT], f64), ColorParseError> {
        self.expect(b'(')?;
        let mut channels = [0.0; CHANNEL_COUNT];
        for (index, channel) in channels.iter_mut().enumerate() {
            let number = self.function_number()?;
            self.separator_space();
            let scale = if self.current() == Some(b'%') {
                self.position += 1;
                PERCENT_COLOR_SCALE
            } else {
                f64::from(MAX_COLOR_CHANNEL)
            };
            *channel = (number / scale).clamp(0.0, 1.0);
            if index + 1 < CHANNEL_COUNT {
                self.expect(b',')?;
            }
        }
        let alpha = if has_alpha {
            self.expect(b',')?;
            self.function_number()?.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.expect(b')')?;
        self.separator_space();
        if self.position != self.input.len() {
            return Err(self.error(ColorParseErrorKind::Syntax));
        }
        Ok((channels, alpha))
    }

    fn error(&self, kind: ColorParseErrorKind) -> ColorParseError {
        ColorParseError {
            kind,
            offset: self.position,
        }
    }

    // GDK numbers accept C hexadecimal floats besides decimals.
    fn function_number(&mut self) -> Result<f64, ColorParseError> {
        if !self.gdk {
            return self.number();
        }
        self.whitespace();
        let start = self.position;
        let negative = self.current() == Some(b'-');
        let sign_bytes = usize::from(matches!(self.current(), Some(b'+' | b'-')));
        let prefix = self.input.as_bytes().get(start + sign_bytes..);
        if prefix.is_some_and(|bytes| bytes.starts_with(b"0x") || bytes.starts_with(b"0X")) {
            self.hex_number(start, sign_bytes, negative, false)
        } else {
            self.number()
        }
    }

    // A prefix parse stops before an incomplete binary exponent and keeps out-of-range values;
    // a full parse rejects both.
    fn hex_number(
        &mut self,
        start: usize,
        sign_bytes: usize,
        negative: bool,
        prefix: bool,
    ) -> Result<f64, ColorParseError> {
        self.position = start + sign_bytes + b"0x".len();
        let mut significand = BinaryColorSignificand::default();
        let integer_start = self.position;
        while let Some(digit) = self.current().and_then(color_hex_digit) {
            significand.push(digit);
            self.position += 1;
        }
        let integer_digits = self.position - integer_start;
        let mut fractional_digits = 0;
        if self.current() == Some(b'.') {
            self.position += 1;
            let fractional_start = self.position;
            while let Some(digit) = self.current().and_then(color_hex_digit) {
                significand.push(digit);
                self.position += 1;
            }
            fractional_digits = self.position - fractional_start;
        }
        if integer_digits + fractional_digits == 0 {
            return Err(ColorParseError {
                kind: ColorParseErrorKind::Syntax,
                offset: start,
            });
        }
        let mut exponent = 0_i32;
        if matches!(self.current(), Some(b'p' | b'P')) {
            let marker = self.position;
            self.position += 1;
            let negative_exponent = self.current() == Some(b'-');
            if matches!(self.current(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            let exponent_start = self.position;
            while let Some(digit @ b'0'..=b'9') = self.current() {
                exponent = exponent
                    .saturating_mul(10)
                    .saturating_add(i32::from(digit - b'0'));
                self.position += 1;
            }
            if self.position == exponent_start {
                if prefix {
                    self.position = marker;
                } else {
                    return Err(self.error(ColorParseErrorKind::Syntax));
                }
            }
            if negative_exponent {
                exponent = -exponent;
            }
        }
        significand
            .to_f64(exponent, fractional_digits, negative, !prefix)
            .ok_or(ColorParseError {
                kind: ColorParseErrorKind::NumberRange,
                offset: start,
            })
    }

    // Returns the number of decimal digits consumed and whether any was nonzero.
    fn digits(&mut self) -> (usize, bool) {
        let start = self.position;
        let mut nonzero = false;
        while let Some(byte @ b'0'..=b'9') = self.current() {
            nonzero |= byte != b'0';
            self.position += 1;
        }
        (self.position - start, nonzero)
    }

    // Decimal numbers reject overflow, subnormal results and nonzero digits rounding to zero.
    fn number(&mut self) -> Result<f64, ColorParseError> {
        self.whitespace();
        let start = self.position;
        if matches!(self.current(), Some(b'+' | b'-')) {
            self.position += 1;
        }
        let (integer, integer_nonzero) = self.digits();
        let (fraction, fraction_nonzero) = if self.current() == Some(b'.') {
            self.position += 1;
            self.digits()
        } else {
            (0, false)
        };
        if integer + fraction == 0 {
            return Err(ColorParseError {
                kind: ColorParseErrorKind::Syntax,
                offset: start,
            });
        }
        if matches!(self.current(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.current(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            let exponent_start = self.position;
            while self.current().is_some_and(|byte| byte.is_ascii_digit()) {
                self.position += 1;
            }
            if self.position == exponent_start {
                return Err(self.error(ColorParseErrorKind::Syntax));
            }
        }
        let range = ColorParseError {
            kind: ColorParseErrorKind::NumberRange,
            offset: start,
        };
        let number = self.input[start..self.position]
            .parse::<f64>()
            .map_err(|_| range)?;
        if !number.is_finite()
            || (number != 0.0 && number.abs() < f64::MIN_POSITIVE)
            || (number == 0.0 && (integer_nonzero || fraction_nonzero))
        {
            return Err(range);
        }
        Ok(number)
    }
}

// Portable C-punctuation numeric prefix (value, consumed bytes) for rich-text GValues and spin
// buttons; unlike color syntax it keeps overflow infinity and signed underflow zero.
pub(crate) fn ascii_double_prefix(input: &str) -> Option<(f64, usize)> {
    let mut parser = ColorFunctionParser {
        input,
        position: 0,
        gdk: false,
    };
    parser.whitespace();
    let start = parser.position;
    let negative = parser.current() == Some(b'-');
    let sign_bytes = usize::from(matches!(parser.current(), Some(b'+' | b'-')));
    let unsigned_start = start + sign_bytes;
    let unsigned = input.get(unsigned_start..)?;
    for spelling in ["infinity", "inf", "nan"] {
        if unsigned
            .get(..spelling.len())
            .is_some_and(|text| text.eq_ignore_ascii_case(spelling))
        {
            let mut end = unsigned_start + spelling.len();
            let value = if spelling == "nan" {
                if input.as_bytes().get(end) == Some(&b'(') {
                    let tail = &input[end + 1..];
                    if let Some(close) = tail.find(')') {
                        if tail[..close]
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                        {
                            end += close + 2;
                        }
                    }
                }
                if negative { -f64::NAN } else { f64::NAN }
            } else if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
            return Some((value, end));
        }
    }
    if unsigned.starts_with("0x") || unsigned.starts_with("0X") {
        let digits = &unsigned["0x".len()..];
        if digits.as_bytes().first().is_some_and(u8::is_ascii_hexdigit)
            || digits
                .strip_prefix('.')
                .is_some_and(|tail| tail.as_bytes().first().is_some_and(u8::is_ascii_hexdigit))
        {
            let value = parser.hex_number(start, sign_bytes, negative, true).ok()?;
            return Some((value, parser.position));
        }
    }
    parser.position = unsigned_start;
    let (mut digits, _) = parser.digits();
    if parser.current() == Some(b'.') {
        parser.position += 1;
        digits += parser.digits().0;
    }
    if digits == 0 {
        return None;
    }
    if matches!(parser.current(), Some(b'e' | b'E')) {
        let marker = parser.position;
        parser.position += 1;
        if matches!(parser.current(), Some(b'+' | b'-')) {
            parser.position += 1;
        }
        if parser.digits().0 == 0 {
            parser.position = marker;
        }
    }
    Some((
        input[start..parser.position].parse::<f64>().ok()?,
        parser.position,
    ))
}

fn multiply(matrix: Matrix, color: [f64; CHANNEL_COUNT]) -> [f64; CHANNEL_COUNT] {
    matrix.map(|row| {
        row.into_iter()
            .zip(color)
            .map(|(coefficient, value)| coefficient * value)
            .sum()
    })
}

fn matrix_product(left: Matrix, right: Matrix) -> Matrix {
    std::array::from_fn(|row| {
        std::array::from_fn(|column| {
            (0..CHANNEL_COUNT)
                .map(|index| left[row][index] * right[index][column])
                .sum()
        })
    })
}

/// Shared built-in linear-primary transform for native shader coefficients; channels stay
/// unclipped, transfer encoding and gamut clipping belong to the renderer. No native calls.
pub(crate) fn linear_profile_matrix(
    source: RgbProfile,
    destination: RgbProfile,
) -> [[f64; CHANNEL_COUNT]; CHANNEL_COUNT] {
    if source == destination {
        return std::array::from_fn(|row| {
            std::array::from_fn(|column| if row == column { 1.0 } else { 0.0 })
        });
    }
    let to_xyz = source.to_xyz();
    let from_xyz = destination.from_xyz();
    matrix_product(from_xyz, to_xyz)
}

/// Shared unclipped builtin linear RGB to media-relative D50 XYZ coefficients, with the same
/// primaries and Bradford adaptation as ProfiledColor::to_xyz_d50; no native service.
pub(crate) fn linear_to_xyz_d50_matrix(
    profile: RgbProfile,
) -> [[f64; CHANNEL_COUNT]; CHANNEL_COUNT] {
    let to_xyz = profile.to_xyz();
    matrix_product(D65_TO_D50, to_xyz)
}

/// HSV operates on encoded unit RGB channels. It does not perform profile
/// conversion, linear-light mixing or alpha processing; hue wraps at one turn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HsvColor {
    pub hue: f64,
    pub saturation: f64,
    pub value: f64,
}

pub fn rgb_to_hsv(red: f64, green: f64, blue: f64) -> Result<HsvColor, ColorError> {
    if [red, green, blue]
        .iter()
        .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
    {
        return Err(ColorError);
    }
    let maximum = red.max(green).max(blue);
    let minimum = red.min(green).min(blue);
    let delta = maximum - minimum;
    let saturation = if maximum == 0.0 { 0.0 } else { delta / maximum };
    let hue = if delta == 0.0 {
        0.0
    } else {
        let sector = if maximum == red {
            (green - blue) / delta
        } else if maximum == green {
            2.0 + (blue - red) / delta
        } else {
            4.0 + (red - green) / delta
        };
        (sector / HSV_SECTORS).rem_euclid(1.0)
    };
    Ok(HsvColor {
        hue,
        saturation,
        value: maximum,
    })
}

pub fn hsv_to_rgb(color: HsvColor) -> Result<[f64; CHANNEL_COUNT], ColorError> {
    if [color.hue, color.saturation, color.value]
        .iter()
        .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
    {
        return Err(ColorError);
    }
    let sector = (color.hue % 1.0) * HSV_SECTORS;
    let fraction = sector.fract();
    let low = color.value * (1.0 - color.saturation);
    let descending = color.value * (1.0 - color.saturation * fraction);
    let ascending = color.value * (1.0 - color.saturation * (1.0 - fraction));
    Ok(match sector as u32 {
        0 => [color.value, ascending, low],
        1 => [descending, color.value, low],
        2 => [low, color.value, ascending],
        3 => [low, descending, color.value],
        4 => [ascending, low, color.value],
        _ => [color.value, low, descending],
    })
}

const HSV_SECTORS: f64 = 6.0;
