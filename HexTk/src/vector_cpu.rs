//! Module: hex_toolkit.vector_cpu
//! Purpose: Rasterize prepared vector scenes with parallel Rust workers.
//! Created: 2026-10-05
//! Architecture: Parallel workers rasterize prepared f32 geometry with exact widened-line
//! predicates and ordered profile-linear blending; curves/sampled coverage are approximate.
//! Explicit policy selects per-layer bytes or one linear sample resolve; optional CPU ICC
//! encoding consumes the resolve. Inverse-mapped affine clips admit each paint sample before
//! winding and compositing. Image samples share Vulkan's packed crop/filter/extension records;
//! encoded interpolation converts primaries after filtering.

use crate::color::{ProfiledColor, RgbProfile, linear_to_xyz_d50_matrix};
use crate::icc::{IccError, IccProfile};
use crate::renderer::{RenderError, cpu_workers};
use crate::surface::{CpuSurface, MAX_COLOR_CHANNEL, RgbaPixel};
use crate::vector_path::{PathPoint, add_crossing};
use crate::vector_render::{
    EDGE_COUNT_WORD, FIRST_EDGE_WORD, VECTOR_CLIP_EMPTY, VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE,
    VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE, VECTOR_CLIP_POLICY_WORD, VECTOR_EDGE_WORDS,
    VECTOR_GRADIENT_ALPHA_WORD, VECTOR_GRADIENT_AXIS_X_WORD, VECTOR_GRADIENT_AXIS_Y_WORD,
    VECTOR_GRADIENT_BLUE_WORD, VECTOR_GRADIENT_FLAG, VECTOR_GRADIENT_GREEN_WORD,
    VECTOR_GRADIENT_HEADER_WORDS, VECTOR_GRADIENT_OFFSET_WORD, VECTOR_GRADIENT_ORIGIN_X_WORD,
    VECTOR_GRADIENT_ORIGIN_Y_WORD, VECTOR_GRADIENT_RED_WORD, VECTOR_GRADIENT_REFLECT,
    VECTOR_GRADIENT_REPEAT, VECTOR_GRADIENT_SPREAD_WORD, VECTOR_GRADIENT_STOP_WORDS,
    VECTOR_JOB_PREFIX_WORDS, VECTOR_JOB_WORDS, VECTOR_RADIAL_AXIS_X_WORD,
    VECTOR_RADIAL_AXIS_Y_WORD, VECTOR_RADIAL_GRADIENT_FLAG, VECTOR_RADIAL_HEADER_WORDS,
    VECTOR_RULE_MASK, VectorCompositing, VectorCoverage, VectorScene,
};
use crate::vector_render::{
    VECTOR_AFFINE_CLIP_START, VECTOR_AFFINE_CLIP_WORDS, VECTOR_CLIP_AFFINE,
};
use crate::vector_render::{
    VECTOR_CENTER_COVERAGE_FLAG, VECTOR_SUBPIXEL_BGR, VECTOR_SUBPIXEL_CROSS_SAMPLES,
    VECTOR_SUBPIXEL_FILTER, VECTOR_SUBPIXEL_MASK, VECTOR_SUBPIXEL_SHIFT, VECTOR_SUBPIXEL_STRIPES,
    VECTOR_SUBPIXEL_VBGR, VECTOR_SUBPIXEL_VRGB,
};
use crate::vector_render::{
    VECTOR_CENTER_SAMPLES as CENTER_SAMPLE, VECTOR_FOUR_SAMPLES as FOUR_SAMPLES,
};
use crate::vector_render::{
    VECTOR_CIRCLE_DELTA_X_WORD, VECTOR_CIRCLE_DELTA_Y_WORD, VECTOR_CIRCLE_RADIUS_DELTA_WORD,
    VECTOR_CIRCLE_RADIUS_WORD, VECTOR_ENCODED_GRADIENT_FLAG, VECTOR_TWO_CIRCLE_FLAG,
    VECTOR_TWO_CIRCLE_HEADER_WORDS,
};
use crate::vector_render::{
    VECTOR_IMAGE_DX_WORD, VECTOR_IMAGE_DY_WORD, VECTOR_IMAGE_EXTEND_WORD, VECTOR_IMAGE_FILTER_WORD,
    VECTOR_IMAGE_FLAG, VECTOR_IMAGE_HEADER_WORDS, VECTOR_IMAGE_HEIGHT_WORD,
    VECTOR_IMAGE_INTERPOLATION_WORD, VECTOR_IMAGE_PAD, VECTOR_IMAGE_REFLECT, VECTOR_IMAGE_REPEAT,
    VECTOR_IMAGE_SOURCE_P3_WORD, VECTOR_IMAGE_TEXEL_WORDS, VECTOR_IMAGE_TRANSPARENT,
    VECTOR_IMAGE_WIDTH_WORD, VECTOR_IMAGE_XX_WORD, VECTOR_IMAGE_XY_WORD, VECTOR_IMAGE_YX_WORD,
    VECTOR_IMAGE_YY_WORD,
};
use std::sync::Arc;
use std::thread;

const MINIMUM_X_WORD: usize = 0;
const MINIMUM_Y_WORD: usize = 1;
const MAXIMUM_X_WORD: usize = 2;
const MAXIMUM_Y_WORD: usize = 3;
const FILL_RULE_WORD: usize = 6;
const LINEAR_RED_WORD: usize = 7;
const LINEAR_GREEN_WORD: usize = 8;
const LINEAR_BLUE_WORD: usize = 9;
const OPACITY_WORD: usize = 10;
const NONZERO_FILL_RULE: u32 = 0;
const EDGE_START_X: usize = 0;
const EDGE_START_Y: usize = 1;
const EDGE_END_X: usize = 2;
const EDGE_END_Y: usize = 3;
const GREEN_CHANNEL: usize = 1;
// Stripe queries span the filter's two neighbours on each side of the pixel's three stripes.
const SUBPIXEL_FILTER_SIDE: usize = VECTOR_SUBPIXEL_FILTER.len() / 2;
const SUBPIXEL_STRIPE_QUERIES: usize = VECTOR_SUBPIXEL_STRIPES + 2 * SUBPIXEL_FILTER_SIDE;

// Per-job coverage from the packed rule word; Subpixel keeps stripe axis and channel order.
#[derive(Clone, Copy, PartialEq)]
enum JobCoverage {
    Scene,
    Center,
    Subpixel { vertical: bool, reversed: bool },
}

impl JobCoverage {
    fn from_rule(rule: u32) -> Self {
        let order = (rule & VECTOR_SUBPIXEL_MASK) >> VECTOR_SUBPIXEL_SHIFT;
        if order != 0 {
            return Self::Subpixel {
                vertical: order == VECTOR_SUBPIXEL_VRGB || order == VECTOR_SUBPIXEL_VBGR,
                reversed: order == VECTOR_SUBPIXEL_BGR || order == VECTOR_SUBPIXEL_VBGR,
            };
        }
        if rule & VECTOR_CENTER_COVERAGE_FLAG != 0 {
            Self::Center
        } else {
            Self::Scene
        }
    }
}

struct Edge {
    start: PathPoint,
    end: PathPoint,
}

struct Paint {
    bounds: [f64; 4],
    first: usize,
    count: usize,
    nonzero: bool,
    linear: [f64; 3],
    alpha: f64,
    clip_policy: u32,
    affine_clip: Option<[f32; VECTOR_AFFINE_CLIP_WORDS]>,
    gradient: Option<GradientLocation>,
    image: Option<usize>,
    coverage: JobCoverage,
    // What a fully covered pixel becomes when the paint is solid and opaque.
    opaque: RgbaPixel,
    // An open box that no edge enters, and whether its points are filled.
    interior: Option<([f64; 4], bool)>,
}

// Longer outlines are glyphs and icons, whose pixels are mostly edge pixels.
const INTERIOR_EDGE_LIMIT: usize = 128;

// Shrink the bounds until no edge reaches inside, giving up the fewest whole
// pixels at each step. The winding number of closed contours is the same at
// every point of such a box, so one test answers for all of them.
fn clear_box(edges: &[Edge], bounds: [f64; 4]) -> Option<[f64; 4]> {
    // Contours are stored in drawing order and each must return to its start.
    let mut start = None;
    for (index, edge) in edges.iter().enumerate() {
        let first = *start.get_or_insert(edge.start);
        if edge.end == first {
            start = None;
        } else if edges.get(index + 1).is_none_or(|next| next.start != edge.end) {
            return None;
        }
    }
    let mut area = bounds;
    for edge in edges {
        let low = [
            edge.start.x().min(edge.end.x()),
            edge.start.y().min(edge.end.y()),
        ];
        let high = [
            edge.start.x().max(edge.end.x()),
            edge.start.y().max(edge.end.y()),
        ];
        if high[0] <= area[0] || high[1] <= area[1] || low[0] >= area[2] || low[1] >= area[3] {
            continue;
        }
        let columns = (area[2].floor() - area[0].ceil()).max(0.0);
        let rows = (area[3].floor() - area[1].ceil()).max(0.0);
        let cuts = [
            (high[0], (high[0].ceil() - area[0].ceil()) * rows),
            (high[1], (high[1].ceil() - area[1].ceil()) * columns),
            (low[0], (area[2].floor() - low[0].floor()) * rows),
            (low[1], (area[3].floor() - low[1].floor()) * columns),
        ];
        let side = (1..4).fold(0, |best, side| {
            if cuts[side].1 < cuts[best].1 {
                side
            } else {
                best
            }
        });
        area[side] = cuts[side].0;
    }
    (area[2] - area[0] >= 1.0 && area[3] - area[1] >= 1.0).then_some(area)
}

struct GradientLocation {
    first: usize,
    count: usize,
    radial: bool,
    two_circle: bool,
    encoded: bool,
}

struct Prepared<'a> {
    edges: Vec<Edge>,
    paints: Vec<Paint>,
    words: &'a [u32],
    profile: RgbProfile,
}

fn prepare(scene: &VectorScene) -> Result<Prepared<'_>, RenderError> {
    let words = scene.words();
    let float = |index: usize| f64::from(f32::from_bits(words[index]));
    let point = |x: usize, y: usize| PathPoint::new(float(x), float(y));
    let edges = (0..scene.edges())
        .map(|index| {
            let base = VECTOR_JOB_PREFIX_WORDS + index * VECTOR_EDGE_WORDS;
            Ok(Edge {
                start: point(base + EDGE_START_X, base + EDGE_START_Y)?,
                end: point(base + EDGE_END_X, base + EDGE_END_Y)?,
            })
        })
        .collect::<Result<Vec<Edge>, _>>()
        .map_err(RenderError::VectorPath)?;
    let profile = scene.output_profile();
    let paints = (0..scene.jobs())
        .map(|index| {
            let base = index * VECTOR_JOB_WORDS;
            let mut paint = Paint {
                bounds: [
                    float(base + MINIMUM_X_WORD),
                    float(base + MINIMUM_Y_WORD),
                    float(base + MAXIMUM_X_WORD),
                    float(base + MAXIMUM_Y_WORD),
                ],
                first: words[base + FIRST_EDGE_WORD] as usize,
                count: words[base + EDGE_COUNT_WORD] as usize,
                nonzero: words[base + FILL_RULE_WORD] & VECTOR_RULE_MASK == NONZERO_FILL_RULE,
                linear: [
                    float(base + LINEAR_RED_WORD),
                    float(base + LINEAR_GREEN_WORD),
                    float(base + LINEAR_BLUE_WORD),
                ],
                alpha: float(base + OPACITY_WORD),
                clip_policy: words[base + VECTOR_CLIP_POLICY_WORD],
                affine_clip: (words[base + VECTOR_CLIP_POLICY_WORD] & VECTOR_CLIP_AFFINE != 0)
                    .then(|| {
                        std::array::from_fn(|index| {
                            f32::from_bits(words[base + VECTOR_AFFINE_CLIP_START + index])
                        })
                    }),
                coverage: JobCoverage::from_rule(words[base + FILL_RULE_WORD]),
                image: (words[base + FILL_RULE_WORD] & VECTOR_IMAGE_FLAG != 0)
                    .then(|| words[base + LINEAR_RED_WORD] as usize),
                gradient: (words[base + FILL_RULE_WORD] & VECTOR_GRADIENT_FLAG != 0).then(|| {
                    GradientLocation {
                        first: words[base + LINEAR_RED_WORD] as usize,
                        count: words[base + LINEAR_GREEN_WORD] as usize,
                        two_circle: words[base + FILL_RULE_WORD] & VECTOR_TWO_CIRCLE_FLAG != 0,
                        encoded: words[base + FILL_RULE_WORD] & VECTOR_ENCODED_GRADIENT_FLAG != 0,
                        radial: words[base + FILL_RULE_WORD] & VECTOR_RADIAL_GRADIENT_FLAG != 0,
                    }
                }),
                opaque: RgbaPixel::TRANSPARENT,
                interior: None,
            };
            let sampled = !matches!(paint.coverage, JobCoverage::Subpixel { .. });
            if sampled && paint.gradient.is_none() && paint.image.is_none() {
                // The blend of an opaque source over any pixel, worked once.
                paint.opaque =
                    ProfiledColor::encode_output(paint.linear.map(|c| c + 0.0), 1.0, profile)
                        .color
                        .to_pixel();
            }
            let outline = edges.get(paint.first..paint.first + paint.count);
            if let Some(outline) = outline.filter(|outline| {
                (1..=INTERIOR_EDGE_LIMIT).contains(&outline.len())
                    && paint.clip_policy & VECTOR_CLIP_EMPTY == 0
                    && paint.affine_clip.is_none()
                    && sampled
            }) {
                paint.interior = clear_box(outline, paint.bounds).and_then(|area| {
                    let center = PathPoint::new((area[0] + area[2]) / 2.0, (area[1] + area[3]) / 2.0);
                    Some((area, winds(outline, paint.nonzero, center.ok()?)))
                });
            }
            paint
        })
        .collect();
    Ok(Prepared {
        edges,
        paints,
        words,
        profile,
    })
}

fn winds(edges: &[Edge], nonzero: bool, point: PathPoint) -> bool {
    let mut winding = 0i32;
    for edge in edges {
        if add_crossing(edge.start, edge.end, point, &mut winding) {
            return true;
        }
    }
    if nonzero {
        winding != 0
    } else {
        winding & 1 != 0
    }
}

fn inside(prepared: &Prepared<'_>, paint: &Paint, point: PathPoint) -> bool {
    if let Some((area, filled)) = paint.interior {
        // The box lies within the bounds, so every check below would pass.
        if point.x() > area[0] && point.y() > area[1] && point.x() < area[2] && point.y() < area[3]
        {
            return filled;
        }
    }
    if paint.clip_policy & VECTOR_CLIP_EMPTY != 0
        || paint.count == 0
        || point.x() < paint.bounds[MINIMUM_X_WORD]
        || point.y() < paint.bounds[MINIMUM_Y_WORD]
        || point.x() > paint.bounds[MAXIMUM_X_WORD]
        || point.y() > paint.bounds[MAXIMUM_Y_WORD]
    {
        return false;
    }
    if (paint.clip_policy & VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE != 0
        && point.x() == paint.bounds[MAXIMUM_X_WORD])
        || (paint.clip_policy & VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE != 0
            && point.y() == paint.bounds[MAXIMUM_Y_WORD])
    {
        return false;
    }
    if let Some(clip) = paint.affine_clip {
        let x = clip[0] * point.x() as f32 + clip[1] * point.y() as f32 + clip[4];
        let y = clip[2] * point.x() as f32 + clip[3] * point.y() as f32 + clip[5];
        if x < clip[6] || y < clip[7] || x >= clip[8] || y >= clip[9] {
            return false;
        }
    }
    winds(
        &prepared.edges[paint.first..paint.first + paint.count],
        paint.nonzero,
        point,
    )
}

fn blend(
    pixel: RgbaPixel,
    paint: &Paint,
    covered: usize,
    samples: usize,
    profile: RgbProfile,
) -> RgbaPixel {
    let source_alpha = paint.alpha * covered as f64 / samples as f64;
    if source_alpha == 0.0 {
        return pixel;
    }
    // An opaque source replaces the pixel, which then needs no decoding.
    if source_alpha == 1.0 {
        return paint.opaque;
    }
    let destination = ProfiledColor::from_pixel(pixel, profile);
    let destination_alpha = destination.alpha();
    let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    let source_weight = source_alpha / output_alpha;
    let destination_weight = destination_alpha * (1.0 - source_alpha) / output_alpha;
    let destination_linear = destination.linear_in(profile);
    let linear = std::array::from_fn(|index| {
        paint.linear[index] * source_weight + destination_linear[index] * destination_weight
    });
    ProfiledColor::encode_output(linear, output_alpha, profile)
        .color
        .to_pixel()
}

// Filtered [red, green, blue] coverage: stripe areas from two cross-axis queries each, then the
// five-tap filter centered on every stripe; reversed orders put blue on the first stripe.
fn subpixel_coverage(
    prepared: &Prepared<'_>,
    paint: &Paint,
    x: u32,
    y: u32,
    vertical: bool,
    reversed: bool,
) -> Result<[f64; 3], RenderError> {
    let stripes = VECTOR_SUBPIXEL_STRIPES as f64;
    let mut areas = [0.0; SUBPIXEL_STRIPE_QUERIES];
    for (index, area) in areas.iter_mut().enumerate() {
        let along = (index as f64 - SUBPIXEL_FILTER_SIDE as f64 + 0.5) / stripes;
        let mut covered = 0usize;
        for cross in VECTOR_SUBPIXEL_CROSS_SAMPLES {
            let (dx, dy) = if vertical {
                (cross, along)
            } else {
                (along, cross)
            };
            let point = PathPoint::new(f64::from(x) + dx, f64::from(y) + dy)
                .map_err(RenderError::VectorPath)?;
            covered += usize::from(inside(prepared, paint, point));
        }
        *area = covered as f64 / VECTOR_SUBPIXEL_CROSS_SAMPLES.len() as f64;
    }
    let mut filtered: [f64; 3] = std::array::from_fn(|stripe| {
        VECTOR_SUBPIXEL_FILTER
            .iter()
            .enumerate()
            .map(|(tap, weight)| weight * areas[stripe + tap])
            .sum::<f64>()
            .min(1.0)
    });
    if reversed {
        filtered.reverse();
    }
    Ok(filtered)
}

// Subpixel stripe axis and order for solid paints; gradients and images use area coverage.
fn solid_subpixel(paint: &Paint) -> Option<(bool, bool)> {
    match paint.coverage {
        JobCoverage::Subpixel { vertical, reversed }
            if paint.gradient.is_none() && paint.image.is_none() =>
        {
            Some((vertical, reversed))
        }
        _ => None,
    }
}

// Component-alpha source-over: every channel uses its own coverage; alpha follows green, as in
// LCD glyph masks.
fn blend_components(
    pixel: RgbaPixel,
    paint: &Paint,
    coverage: [f64; 3],
    profile: RgbProfile,
) -> RgbaPixel {
    let source = coverage.map(|value| paint.alpha * value);
    let destination = ProfiledColor::from_pixel(pixel, profile);
    let destination_alpha = destination.alpha();
    let output_alpha = source[GREEN_CHANNEL] + destination_alpha * (1.0 - source[GREEN_CHANNEL]);
    if source == [0.0; 3] || output_alpha == 0.0 {
        return pixel;
    }
    let destination_linear = destination.linear_in(profile);
    let linear = std::array::from_fn(|index| {
        (paint.linear[index] * source[index]
            + destination_linear[index] * destination_alpha * (1.0 - source[index]))
            / output_alpha
    });
    ProfiledColor::encode_output(linear, output_alpha, profile)
        .color
        .to_pixel()
}

#[derive(Clone, Copy)]
struct LinearSample {
    premultiplied: [f64; 3],
    alpha: f64,
}

fn image_index(value: i64, size: u32, extend: u32) -> Option<usize> {
    let size = i64::from(size);
    let index = match extend {
        VECTOR_IMAGE_PAD => value.clamp(0, size - 1),
        VECTOR_IMAGE_TRANSPARENT => {
            if value < 0 || value >= size {
                return None;
            }
            value
        }
        VECTOR_IMAGE_REPEAT => value.rem_euclid(size),
        VECTOR_IMAGE_REFLECT => {
            let index = value.rem_euclid(2 * size);
            if index < size {
                index
            } else {
                2 * size - 1 - index
            }
        }
        _ => return None,
    };
    Some(index as usize)
}

fn image_sample(
    prepared: &Prepared<'_>,
    first: usize,
    point: PathPoint,
    samples: usize,
) -> LinearSample {
    let words = prepared.words;
    let scalar = |word: usize| f64::from(f32::from_bits(words[first + word]));
    let x = point.x() * scalar(VECTOR_IMAGE_XX_WORD)
        + point.y() * scalar(VECTOR_IMAGE_XY_WORD)
        + scalar(VECTOR_IMAGE_DX_WORD);
    let y = point.x() * scalar(VECTOR_IMAGE_YX_WORD)
        + point.y() * scalar(VECTOR_IMAGE_YY_WORD)
        + scalar(VECTOR_IMAGE_DY_WORD);
    let width = words[first + VECTOR_IMAGE_WIDTH_WORD];
    let height = words[first + VECTOR_IMAGE_HEIGHT_WORD];
    let extend = words[first + VECTOR_IMAGE_EXTEND_WORD];
    let texel = |x: i64, y: i64| {
        let Some(x) = image_index(x, width, extend) else {
            return [0.0; 4];
        };
        let Some(y) = image_index(y, height, extend) else {
            return [0.0; 4];
        };
        let offset =
            first + VECTOR_IMAGE_HEADER_WORDS + (y * width as usize + x) * VECTOR_IMAGE_TEXEL_WORDS;
        std::array::from_fn(|component| f64::from(f32::from_bits(words[offset + component])))
    };
    let rgba = if words[first + VECTOR_IMAGE_FILTER_WORD] == 0 {
        texel(x.floor() as i64, y.floor() as i64)
    } else {
        let x = x - 0.5;
        let y = y - 0.5;
        let ix = x.floor() as i64;
        let iy = y.floor() as i64;
        let fx = x - x.floor();
        let fy = y - y.floor();
        let a = texel(ix, iy);
        let b = texel(ix + 1, iy);
        let c = texel(ix, iy + 1);
        let d = texel(ix + 1, iy + 1);
        std::array::from_fn(|component| {
            let top = a[component] * (1.0 - fx) + b[component] * fx;
            let bottom = c[component] * (1.0 - fx) + d[component] * fx;
            top * (1.0 - fy) + bottom * fy
        })
    };
    let alpha = rgba[3];
    if alpha < f64::from(f32::MIN_POSITIVE) * samples as f64 {
        return LinearSample {
            premultiplied: [0.0; 3],
            alpha: 0.0,
        };
    }
    let mut premultiplied = [rgba[0], rgba[1], rgba[2]];
    if words[first + VECTOR_IMAGE_INTERPOLATION_WORD] != 0 {
        let profile = if words[first + VECTOR_IMAGE_SOURCE_P3_WORD] != 0 {
            RgbProfile::DisplayP3
        } else {
            RgbProfile::Srgb
        };
        let Ok(color) = ProfiledColor::new(
            premultiplied.map(|value| (value / alpha).clamp(0.0, 1.0)),
            alpha,
            profile,
        ) else {
            return LinearSample {
                premultiplied: [0.0; 3],
                alpha: 0.0,
            };
        };
        premultiplied = color.linear_in(prepared.profile).map(|value| value * alpha);
    }
    LinearSample {
        premultiplied,
        alpha,
    }
}

fn paint_sample(
    prepared: &Prepared<'_>,
    paint: &Paint,
    point: PathPoint,
    samples: usize,
) -> LinearSample {
    if let Some(first) = paint.image {
        return image_sample(prepared, first, point, samples);
    }
    let Some(gradient) = &paint.gradient else {
        return LinearSample {
            premultiplied: paint.linear.map(|value| value * paint.alpha),
            alpha: paint.alpha,
        };
    };
    let words = prepared.words;
    let scalar = |index| f64::from(f32::from_bits(words[index]));
    let first = gradient.first;
    let delta = [
        point.x() - scalar(first + VECTOR_GRADIENT_ORIGIN_X_WORD),
        point.y() - scalar(first + VECTOR_GRADIENT_ORIGIN_Y_WORD),
    ];
    let projected = delta[0] * scalar(first + VECTOR_GRADIENT_AXIS_X_WORD)
        + delta[1] * scalar(first + VECTOR_GRADIENT_AXIS_Y_WORD);
    let parameter = if gradient.radial {
        let second = delta[0] * scalar(first + VECTOR_RADIAL_AXIS_X_WORD)
            + delta[1] * scalar(first + VECTOR_RADIAL_AXIS_Y_WORD);
        if gradient.two_circle {
            let circles = [
                scalar(first + VECTOR_CIRCLE_DELTA_X_WORD),
                scalar(first + VECTOR_CIRCLE_DELTA_Y_WORD),
                scalar(first + VECTOR_CIRCLE_RADIUS_WORD),
                scalar(first + VECTOR_CIRCLE_RADIUS_DELTA_WORD),
            ];
            let Some(parameter) = circle_parameter([projected, second], circles) else {
                return LinearSample {
                    premultiplied: [0.0; 3],
                    alpha: 0.0,
                };
            };
            parameter
        } else {
            (projected * projected + second * second).sqrt()
        }
    } else {
        projected
    };
    let parameter = match words[first + VECTOR_GRADIENT_SPREAD_WORD] {
        VECTOR_GRADIENT_REPEAT => parameter - parameter.floor(),
        VECTOR_GRADIENT_REFLECT => {
            let period = parameter - (parameter * 0.5).floor() * 2.0;
            if period > 1.0 { 2.0 - period } else { period }
        }
        _ => parameter.clamp(0.0, 1.0),
    };
    let start = first
        + if gradient.two_circle {
            VECTOR_TWO_CIRCLE_HEADER_WORDS
        } else if gradient.radial {
            VECTOR_RADIAL_HEADER_WORDS
        } else {
            VECTOR_GRADIENT_HEADER_WORDS
        };
    let read = |index: usize| {
        let base = start + index * VECTOR_GRADIENT_STOP_WORDS;
        LinearSample {
            premultiplied: [
                scalar(base + VECTOR_GRADIENT_RED_WORD),
                scalar(base + VECTOR_GRADIENT_GREEN_WORD),
                scalar(base + VECTOR_GRADIENT_BLUE_WORD),
            ],
            alpha: scalar(base + VECTOR_GRADIENT_ALPHA_WORD),
        }
    };
    let mut lower = 0;
    let mut result = read(gradient.count - 1);
    for upper in 1..gradient.count {
        let upper_offset =
            scalar(start + upper * VECTOR_GRADIENT_STOP_WORDS + VECTOR_GRADIENT_OFFSET_WORD);
        if parameter < upper_offset {
            let lower_offset =
                scalar(start + lower * VECTOR_GRADIENT_STOP_WORDS + VECTOR_GRADIENT_OFFSET_WORD);
            let weight =
                ((parameter - lower_offset) / (upper_offset - lower_offset)).clamp(0.0, 1.0);
            let a = read(lower);
            let b = read(upper);
            result = LinearSample {
                premultiplied: std::array::from_fn(|index| {
                    a.premultiplied[index]
                        + (b.premultiplied[index] - a.premultiplied[index]) * weight
                }),
                alpha: a.alpha + (b.alpha - a.alpha) * weight,
            };
            break;
        }
        lower = upper;
    }
    // Interpolated opacity can become subnormal even with normal stop alphas.
    // Both rasterizers drop these samples before blending or unpremultiplication.
    if result.alpha < f64::from(f32::MIN_POSITIVE) * samples as f64 {
        return LinearSample {
            premultiplied: [0.0; 3],
            alpha: 0.0,
        };
    }
    if gradient.encoded {
        let Ok(color) = ProfiledColor::new(
            result.premultiplied.map(|v| v.clamp(0.0, 1.0)),
            result.alpha,
            RgbProfile::Srgb,
        ) else {
            return LinearSample {
                premultiplied: [0.0; 3],
                alpha: 0.0,
            };
        };
        result.premultiplied = color
            .linear_in(prepared.profile)
            .map(|value| value * result.alpha);
    }
    result
}

// Solve |p-t*d|² = (r+t*dr)² before stop extension with the stable quadratic form. Invalid
// circles leave the sample transparent; the later circle wins.
fn circle_parameter(point: [f64; 2], circles: [f64; 4]) -> Option<f64> {
    let [dx, dy, radius, dr] = circles;
    let a = dx * dx + dy * dy - dr * dr;
    let b = point[0] * dx + point[1] * dy + radius * dr;
    let c = point[0] * point[0] + point[1] * point[1] - radius * radius;
    let valid = |t: f64| t.is_finite() && radius + t * dr >= 0.0;
    if a == 0.0 {
        if b == 0.0 {
            return None;
        }
        let t = c / (2.0 * b);
        return valid(t).then_some(t);
    }
    let discriminant = b * b - a * c;
    if discriminant < 0.0 {
        return None;
    }
    let root = discriminant.sqrt();
    let q = b + root.copysign(b);
    let candidates = if q == 0.0 { [b / a; 2] } else { [q / a, c / q] };
    candidates
        .into_iter()
        .filter(|t| valid(*t))
        .max_by(f64::total_cmp)
}

fn blend_gradient(
    pixel: RgbaPixel,
    sum: LinearSample,
    samples: usize,
    profile: RgbProfile,
) -> RgbaPixel {
    let source_alpha = sum.alpha / samples as f64;
    if source_alpha == 0.0 {
        return pixel;
    }
    let destination = ProfiledColor::from_pixel(pixel, profile);
    let target_weight = destination.alpha() * (1.0 - source_alpha);
    let output_alpha = source_alpha + target_weight;
    let target = destination.linear_in(profile);
    let linear = std::array::from_fn(|index| {
        (sum.premultiplied[index] / samples as f64 + target[index] * target_weight) / output_alpha
    });
    ProfiledColor::encode_output(linear, output_alpha, profile)
        .color
        .to_pixel()
}

fn resolve_linear_pixel(
    scene: &VectorScene,
    prepared: &Prepared<'_>,
    x: u32,
    y: u32,
    offsets: &[[f64; 2]],
    candidates: Option<&[u32]>,
) -> Result<LinearResolved, RenderError> {
    let background = ProfiledColor::from_pixel(scene.background(), scene.output_profile());
    let alpha = background.alpha();
    let linear = background.linear_in(scene.output_profile());
    let initial = LinearSample {
        premultiplied: linear.map(|value| value * alpha),
        alpha,
    };
    let mut samples = [initial; FOUR_SAMPLES.len()];
    let mut painted = false;
    let count = candidates.map_or(prepared.paints.len(), <[u32]>::len);
    for candidate in 0..count {
        let index = candidates.map_or(candidate, |jobs| jobs[candidate] as usize);
        let paint = &prepared.paints[index];
        if paint.alpha == 0.0 {
            continue;
        }
        if let Some((vertical, reversed)) = solid_subpixel(paint) {
            let source = subpixel_coverage(prepared, paint, x, y, vertical, reversed)?
                .map(|value| paint.alpha * value);
            if source == [0.0; 3] {
                continue;
            }
            for sample in samples.iter_mut().take(offsets.len()) {
                for (index, destination) in sample.premultiplied.iter_mut().enumerate() {
                    *destination =
                        paint.linear[index] * source[index] + *destination * (1.0 - source[index]);
                }
                sample.alpha = source[GREEN_CHANNEL] + sample.alpha * (1.0 - source[GREEN_CHANNEL]);
            }
            painted = true;
            continue;
        }
        let center = PathPoint::new(
            f64::from(x) + CENTER_SAMPLE[0][0],
            f64::from(y) + CENTER_SAMPLE[0][1],
        )
        .map_err(RenderError::VectorPath)?;
        let center_inside =
            paint.coverage == JobCoverage::Center && inside(prepared, paint, center);
        for (sample, offset) in samples.iter_mut().zip(offsets) {
            let mut point = PathPoint::new(f64::from(x) + offset[0], f64::from(y) + offset[1])
                .map_err(RenderError::VectorPath)?;
            if paint.coverage == JobCoverage::Center {
                if !center_inside {
                    continue;
                }
                point = center;
            } else if !inside(prepared, paint, point) {
                continue;
            }
            let source = paint_sample(prepared, paint, point, offsets.len());
            if source.alpha == 0.0 {
                continue;
            }
            let remaining = 1.0 - source.alpha;
            for (destination, source) in sample.premultiplied.iter_mut().zip(source.premultiplied) {
                *destination = source + *destination * remaining;
            }
            sample.alpha = source.alpha + sample.alpha * remaining;
            painted = true;
        }
    }
    if !painted {
        return Ok(LinearResolved {
            linear,
            alpha,
            painted: false,
        });
    }
    let mut sum = [0.0; 3];
    let mut alpha_sum = 0.0;
    for sample in &samples[..offsets.len()] {
        for (sum, value) in sum.iter_mut().zip(sample.premultiplied) {
            *sum += value;
        }
        alpha_sum += sample.alpha;
    }
    // Positive admitted paint on at least one sample makes alpha_sum positive;
    // division by the summed alpha resolves the averaged premultiplied color.
    let straight = sum.map(|value| value / alpha_sum);
    Ok(LinearResolved {
        linear: straight,
        alpha: alpha_sum / offsets.len() as f64,
        painted: true,
    })
}

struct LinearResolved {
    linear: [f64; 3],
    alpha: f64,
    painted: bool,
}

// A pixel no edge touches is decided by boxes alone, from the last paint down: a paint
// whose bounds miss the pixel or whose empty interior holds it adds nothing, and an opaque
// solid paint whose filled interior holds it is the pixel, whatever lies beneath.
fn settled_pixel(
    scene: &VectorScene,
    prepared: &Prepared<'_>,
    x: u32,
    y: u32,
    candidates: Option<&[u32]>,
) -> Option<RgbaPixel> {
    let (left, top) = (f64::from(x), f64::from(y));
    let (right, bottom) = (left + 1.0, top + 1.0);
    let count = candidates.map_or(prepared.paints.len(), <[u32]>::len);
    for candidate in (0..count).rev() {
        let index = candidates.map_or(candidate, |jobs| jobs[candidate] as usize);
        let paint = &prepared.paints[index];
        // Subpixel filters read beyond their own pixel.
        let reach = match paint.coverage {
            JobCoverage::Subpixel { .. } => 2.0,
            _ => 0.0,
        };
        if paint.alpha == 0.0
            || paint.count == 0
            || paint.clip_policy & VECTOR_CLIP_EMPTY != 0
            || right + reach <= paint.bounds[MINIMUM_X_WORD]
            || bottom + reach <= paint.bounds[MINIMUM_Y_WORD]
            || left - reach >= paint.bounds[MAXIMUM_X_WORD]
            || top - reach >= paint.bounds[MAXIMUM_Y_WORD]
        {
            continue;
        }
        let (area, filled) = paint.interior?;
        if left < area[0] || top < area[1] || right > area[2] || bottom > area[3] {
            return None;
        }
        if filled {
            let opaque = paint.alpha == 1.0 && paint.gradient.is_none() && paint.image.is_none();
            return opaque.then_some(paint.opaque);
        }
    }
    Some(scene.background())
}

fn quantized_pixel(
    scene: &VectorScene,
    prepared: &Prepared<'_>,
    x: u32,
    y: u32,
    samples: &[[f64; 2]],
    candidates: Option<&[u32]>,
) -> Result<RgbaPixel, RenderError> {
    if let Some(pixel) = settled_pixel(scene, prepared, x, y, candidates) {
        return Ok(pixel);
    }
    let mut pixel = scene.background();
    let count = candidates.map_or(prepared.paints.len(), <[u32]>::len);
    for candidate in 0..count {
        let index = candidates.map_or(candidate, |jobs| jobs[candidate] as usize);
        let paint = &prepared.paints[index];
        if paint.alpha == 0.0 {
            continue;
        }
        let samples: &[[f64; 2]] = if paint.coverage == JobCoverage::Center {
            &CENTER_SAMPLE
        } else {
            samples
        };
        if let Some((vertical, reversed)) = solid_subpixel(paint) {
            let coverage = subpixel_coverage(prepared, paint, x, y, vertical, reversed)?;
            pixel = blend_components(pixel, paint, coverage, scene.output_profile());
            continue;
        }
        if paint.gradient.is_some() || paint.image.is_some() {
            let mut sum = LinearSample {
                premultiplied: [0.0; 3],
                alpha: 0.0,
            };
            for offset in samples {
                let point = PathPoint::new(f64::from(x) + offset[0], f64::from(y) + offset[1])
                    .map_err(RenderError::VectorPath)?;
                if !inside(prepared, paint, point) {
                    continue;
                }
                let source = paint_sample(prepared, paint, point, samples.len());
                for (destination, value) in sum.premultiplied.iter_mut().zip(source.premultiplied) {
                    *destination += value;
                }
                sum.alpha += source.alpha;
            }
            if sum.alpha == 0.0 {
                continue;
            }
            pixel = blend_gradient(pixel, sum, samples.len(), scene.output_profile());
            continue;
        }
        let mut covered = 0;
        for offset in samples {
            let point = PathPoint::new(f64::from(x) + offset[0], f64::from(y) + offset[1])
                .map_err(RenderError::VectorPath)?;
            covered += usize::from(inside(prepared, paint, point));
        }
        if covered == 0 {
            continue;
        }
        pixel = blend(pixel, paint, covered, samples.len(), scene.output_profile());
    }
    Ok(pixel)
}

// Only private built-in/ICC encoders use this traversal. Geometry, bins, strip
// allocation and joined-worker failure handling are shared, without public hooks.
fn strip<E, F>(
    scene: &VectorScene,
    prepared: &Prepared<'_>,
    rows: std::ops::Range<u32>,
    encode: &F,
) -> Result<Vec<RgbaPixel>, E>
where
    F: Fn(&Prepared<'_>, u32, u32, &[[f64; 2]], Option<&[u32]>) -> Result<RgbaPixel, E>,
{
    let width = scene.dimensions().width();
    let samples: &[[f64; 2]] = match scene.coverage() {
        VectorCoverage::Center => &CENTER_SAMPLE,
        VectorCoverage::FourSamples => &FOUR_SAMPLES,
    };
    let mut pixels = Vec::with_capacity(rows.len() * width as usize);
    for y in rows {
        for x in 0..width {
            pixels.push(encode(prepared, x, y, samples, scene.tile_jobs(x, y))?);
        }
    }
    Ok(pixels)
}

fn render_pixels<E, F>(scene: &VectorScene, encode: F) -> Result<CpuSurface, E>
where
    E: From<RenderError> + Send,
    F: Fn(&Prepared<'_>, u32, u32, &[[f64; 2]], Option<&[u32]>) -> Result<RgbaPixel, E> + Sync,
{
    let prepared = prepare(scene)?;
    let dimensions = scene.dimensions();
    let height = dimensions.height();
    let workers = cpu_workers(dimensions) as u32;
    if workers == 1 {
        let pixels = strip(scene, &prepared, 0..height, &encode)?;
        return CpuSurface::from_pixels(dimensions, pixels)
            .map_err(|error| E::from(RenderError::Surface(error)));
    }
    let strips = thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut first = 0;
        for index in 0..workers {
            let rows = height / workers + u32::from(index < height % workers);
            let range = first..first + rows;
            first += rows;
            let (prepared, encode) = (&prepared, &encode);
            let spawned = thread::Builder::new()
                .name("hex-toolkit-cpu-vector".into())
                .spawn_scoped(scope, move || strip(scene, prepared, range, encode));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(error) => return Err(E::from(RenderError::WorkerSpawn(error))),
            }
        }
        // Workers are joined here; a panicking strip reports WorkerPanic instead of unwinding.
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(E::from(RenderError::WorkerPanic)))
            })
            .collect::<Result<Vec<_>, E>>()
    })?;
    CpuSurface::from_pixels(dimensions, strips.concat())
        .map_err(|error| E::from(RenderError::Surface(error)))
}

/// Rasterize admitted, quantized binary32 geometry with exact widened-line predicates; curves
/// and GPU agreement are approximate. Workers join before errors return; keep off UI callbacks.
pub fn render_vector_cpu(scene: &VectorScene) -> Result<CpuSurface, RenderError> {
    render_pixels::<RenderError, _>(scene, |prepared, x, y, samples, candidates| {
        if scene.compositing() == VectorCompositing::QuantizedLayers {
            return quantized_pixel(scene, prepared, x, y, samples, candidates);
        }
        let resolved = resolve_linear_pixel(scene, prepared, x, y, samples, candidates)?;
        if !resolved.painted {
            return Ok(scene.background());
        }
        let profile = scene.output_profile();
        let encoded = ProfiledColor::encode_output(resolved.linear, resolved.alpha, profile);
        Ok(encoded.color.to_pixel())
    })
}

/// Original CPU geometry/storage or ICC profile failure.
#[derive(Debug)]
pub enum CpuIccVectorError {
    Render(RenderError),
    Profile(IccError),
}

impl From<RenderError> for CpuIccVectorError {
    fn from(source: RenderError) -> Self {
        Self::Render(source)
    }
}

impl std::fmt::Display for CpuIccVectorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Render(source) => write!(formatter, "CPU ICC raster failed: {source:?}"),
            Self::Profile(source) => write!(formatter, "CPU ICC conversion failed: {source:?}"),
        }
    }
}

impl std::error::Error for CpuIccVectorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Render(RenderError::WorkerSpawn(source))
            | Self::Profile(IccError::Io(source)) => Some(source),
            _ => None,
        }
    }
}

/// CPU final ICC: LinearSamples converts unclipped resolved RGB, QuantizedLayers its rounded
/// composition; every pixel's inverse work is admitted before any storage or worker exists.
pub fn render_vector_cpu_with_icc(
    scene: &VectorScene,
    output_profile: Arc<IccProfile>,
) -> Result<CpuSurface, CpuIccVectorError> {
    output_profile
        .admit_inverse_work(scene.dimensions().pixel_count())
        .map_err(CpuIccVectorError::Profile)?;
    let matrix = linear_to_xyz_d50_matrix(scene.output_profile());
    let channel = |value: f64| (value.clamp(0.0, 1.0) * f64::from(MAX_COLOR_CHANNEL)).round() as u8;
    render_pixels::<CpuIccVectorError, _>(scene, |prepared, x, y, samples, candidates| {
        let (linear, alpha) = if scene.compositing() == VectorCompositing::LinearSamples {
            let resolved = resolve_linear_pixel(scene, prepared, x, y, samples, candidates)?;
            (resolved.linear, channel(resolved.alpha))
        } else {
            let working = quantized_pixel(scene, prepared, x, y, samples, candidates)?;
            let color = ProfiledColor::from_pixel(working, scene.output_profile());
            (color.linear_in(scene.output_profile()), working.alpha)
        };
        let xyz = matrix.map(|row| {
            row.into_iter()
                .zip(linear)
                .map(|(coefficient, value)| coefficient * value)
                .sum()
        });
        let converted = output_profile
            .from_pcs_xyz(xyz)
            .map_err(CpuIccVectorError::Profile)?;
        let [red, green, blue] = converted.channels.map(channel);
        Ok(RgbaPixel::new(red, green, blue, alpha))
    })
}
