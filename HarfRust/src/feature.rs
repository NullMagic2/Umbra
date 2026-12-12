use crate::{text_parser::TextParser, Tag};
use core::{
    ops::{Bound, RangeBounds},
    str::FromStr,
};

/// An OpenType feature and the text range where it applies.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Hash, Debug)]
pub struct Feature {
    /// OpenType feature tag.
    pub tag: Tag,
    /// Value assigned to the feature, usually `0` to disable or `1` to enable it.
    pub value: u32,
    /// First cluster index to which the feature applies.
    pub start: u32,
    /// Upper cluster index of the feature's range.
    pub end: u32,
}

impl Feature {
    /// Start index for a feature that applies to the whole buffer.
    pub const GLOBAL_START: u32 = 0;
    /// End index for a feature that applies to the whole buffer.
    pub const GLOBAL_END: u32 = u32::MAX;

    /// Creates a feature for the given tag, value, and cluster range.
    pub fn new(tag: Tag, value: u32, range: impl RangeBounds<usize>) -> Feature {
        let max = Self::GLOBAL_END as usize;
        let start = match range.start_bound() {
            Bound::Included(&included) => included.min(max) as u32,
            Bound::Excluded(&excluded) => excluded.min(max - 1) as u32 + 1,
            Bound::Unbounded => Self::GLOBAL_START,
        };
        let end = match range.end_bound() {
            Bound::Included(&included) => included.min(max) as u32,
            Bound::Excluded(&excluded) => excluded.saturating_sub(1).min(max) as u32,
            Bound::Unbounded => Self::GLOBAL_END,
        };

        Feature {
            tag,
            value,
            start,
            end,
        }
    }

    pub(crate) fn is_global(&self) -> bool {
        self.start == Self::GLOBAL_START && self.end == Self::GLOBAL_END
    }
}

impl FromStr for Feature {
    type Err = &'static str;

    /// Parses HarfBuzz feature syntax.
    ///
    /// Possible values:
    ///
    /// - `kern` and `+kern` enable kerning globally.
    /// - `-kern` and `kern=0` disable it globally.
    /// - `aalt=2` selects value 2 for the `aalt` feature.
    /// - `kern[5:]` applies from cluster 5 onward.
    /// - `kern[3:5]` applies to clusters 3 and 4.
    /// - `kern[3]` applies to cluster 3.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        fn parse(s: &str) -> Option<Feature> {
            if s.is_empty() {
                return None;
            }

            let mut p = TextParser::new(s);

            // Parse prefix.
            let mut value = 1;
            match p.curr_byte()? {
                b'-' => {
                    value = 0;
                    p.advance(1);
                }
                b'+' => {
                    value = 1;
                    p.advance(1);
                }
                _ => {}
            }

            // Parse tag.
            p.skip_spaces();
            let quote = p.consume_quote();

            let tag = p.consume_tag()?;

            // Force closing quote.
            if let Some(quote) = quote {
                p.consume_byte(quote)?;
            }

            // Parse indices.
            p.skip_spaces();

            let (start, end) = if p.consume_byte(b'[').is_some() {
                let start_opt = p.consume_i32();
                let start = start_opt.unwrap_or(0) as u32; // negative value overflow is ok

                let end = if matches!(p.curr_byte(), Some(b':' | b';')) {
                    p.advance(1);
                    p.consume_i32().unwrap_or(-1) as u32 // negative value overflow is ok
                } else {
                    if start_opt.is_some() && start != Feature::GLOBAL_END {
                        start + 1
                    } else {
                        Feature::GLOBAL_END
                    }
                };

                p.consume_byte(b']')?;

                (start, end)
            } else {
                (Feature::GLOBAL_START, Feature::GLOBAL_END)
            };

            // Parse postfix.
            let had_equal = p.consume_byte(b'=').is_some();
            let value1 = p
                .consume_i32()
                .or_else(|| p.consume_bool().map(|b| b as i32));

            if had_equal && value1.is_none() {
                return None;
            }

            if let Some(value1) = value1 {
                value = value1 as u32; // negative value overflow is ok
            }

            p.skip_spaces();

            if !p.at_end() {
                return None;
            }

            Some(Feature {
                tag,
                value,
                start,
                end,
            })
        }

        parse(s).ok_or("invalid feature")
    }
}
