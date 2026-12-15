//! Module: hex_toolkit::local_time
//! Purpose: Resolve the local civil date and the LC_TIME calendar conventions without libc.
//! Created: 2026-11-12
//! Architecture: GLib local zone rules (TZ naming a TZif v1-v4 file with its POSIX footer, a
//! POSIX TZ string, else /etc/localtime; UTC on failure) and glibc compiled LC_TIME data
//! (LOCPATH, else locale-archive then /usr/lib/locale, with locale.alias) are parsed in Rust.
//! As with setlocale(LC_ALL, ""), a missing category of the environment locale keeps every
//! category C. GDate %x formatting and g_date_set_parse follow GLib 2.84 gdate.c (GLib
//! contributors, LGPL-2.1-or-later) in an independent translation; callers own the results.

use crate::unicode_normalization::{NormalizationForm, full_casefold, normalize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const DAYS_PER_WEEK: u32 = 7;
pub const MONTHS_PER_YEAR: u32 = 12;
const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_DAY: i64 = 86_400;
const EPOCH_WEEKDAY: i64 = 4;
const CIVIL_ERA_DAYS: i64 = 146_097;
const CIVIL_EPOCH_SHIFT: i64 = 719_468;
const CIVIL_ERA_YEARS: i64 = 400;
const CIVIL_MARCH_BASED_MONTHS: i64 = 153;
const CIVIL_YEAR_DAYS: i64 = 365;
const CIVIL_FOUR_YEAR_DAYS: i64 = 1_460;
const CIVIL_CENTURY_DAYS: i64 = 36_524;
const FEBRUARY_LEAP_ORDINAL: u32 = 60;
const MONTH_LENGTHS: [u32; MONTHS_PER_YEAR as usize] =
    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

const TZ_ENVIRONMENT: &str = "TZ";
const TZDIR_ENVIRONMENT: &str = "TZDIR";
const UTC_IDENTIFIER: &str = "UTC";
const ZONEINFO_DIRECTORY: &str = "/usr/share/zoneinfo";
const LOCALTIME_FILE: &str = "/etc/localtime";
const TZIF_MAGIC: &[u8; 4] = b"TZif";
const TZIF_HEADER_BYTES: usize = 44;
const TZIF_COUNTS_OFFSET: usize = 20;
const TZIF_VERSION_OFFSET: usize = 4;
const TZIF_TTINFO_BYTES: usize = 6;
const TZIF_V1_TIME_BYTES: usize = 4;
const TZIF_V2_TIME_BYTES: usize = 8;
const TZIF_LEAP_CORRECTION_BYTES: usize = 4;
const TZIF_MAX_BYTES: u64 = 1 << 20;
const POSIX_MIN_NAME_BYTES: usize = 3;
const POSIX_MAX_OFFSET_HOURS: i64 = 24;
const POSIX_MAX_RULE_HOURS: i64 = 167;
const POSIX_MAX_NUMBER_DIGITS: usize = 9;
const POSIX_DEFAULT_RULE_TIME: i64 = 2 * SECONDS_PER_HOUR;
const POSIX_DEFAULT_RULES: &str = "M3.2.0,M11.1.0";
const POSIX_LAST_WEEK: u32 = 5;
const POSIX_MAX_JULIAN_DAY: u32 = 365;

const LOCPATH_ENVIRONMENT: &str = "LOCPATH";
const LC_ALL_ENVIRONMENT: &str = "LC_ALL";
const LANG_ENVIRONMENT: &str = "LANG";
const C_LOCALE: &str = "C";
const POSIX_LOCALE: &str = "POSIX";
const LOCALE_ARCHIVE: &str = "/usr/lib/locale/locale-archive";
const LOCALE_DIRECTORY: &str = "/usr/lib/locale";
const LOCALE_ALIAS_FILE: &str = "/usr/share/locale/locale.alias";
const LOCALE_NAME_MAX_BYTES: usize = 255;
const LOCALE_ALIAS_MAX_BYTES: u64 = 1 << 20;
const ARCHIVE_MAGIC: u32 = 0xde02_0109;
const ARCHIVE_HEADER_WORDS: usize = 14;
const ARCHIVE_NAMEHASH_OFFSET: usize = 2;
const ARCHIVE_NAMEHASH_SIZE: usize = 4;
const ARCHIVE_STRING_OFFSET: usize = 5;
const ARCHIVE_STRING_USED: usize = 6;
const ARCHIVE_NAMEHASH_ENTRY_WORDS: usize = 3;
const ARCHIVE_CATEGORY_SLOTS: usize = 13;
const ARCHIVE_MAX_TABLE_BYTES: usize = 1 << 24;
const ARCHIVE_MAX_CATEGORY_BYTES: usize = 1 << 22;
const WORD_BYTES: usize = std::mem::size_of::<u32>();
const LOCALE_MAGIC_BASE: u32 = 0x2003_1115;
const LC_TIME_CATEGORY: u32 = 2;
const LC_TIME_MAX_FILE_BYTES: u64 = 1 << 22;
const DIRECTORY_CATEGORY_PREFIX: &str = "SYS_";
const NAMED_CODESET_PREFIX: &str = "iso";

/// glibc category numbers and names; setlocale(LC_ALL, "") loads each one.
const LOCALE_CATEGORIES: [(u32, &str); 12] = [
    (0, "LC_CTYPE"),
    (1, "LC_NUMERIC"),
    (LC_TIME_CATEGORY, "LC_TIME"),
    (3, "LC_COLLATE"),
    (4, "LC_MONETARY"),
    (5, "LC_MESSAGES"),
    (7, "LC_PAPER"),
    (8, "LC_NAME"),
    (9, "LC_ADDRESS"),
    (10, "LC_TELEPHONE"),
    (11, "LC_MEASUREMENT"),
    (12, "LC_IDENTIFICATION"),
];

// glibc langinfo.h LC_TIME item indexes of the wide (UCS-4) strings and week words.
const LC_TIME_WIDE_ABDAY: usize = 52;
const LC_TIME_WIDE_DAY: usize = 59;
const LC_TIME_WIDE_ABMON: usize = 66;
const LC_TIME_WIDE_MON: usize = 78;
const LC_TIME_WIDE_D_FMT: usize = 93;
const LC_TIME_WEEK_1STDAY: usize = 102;
const LC_TIME_FIRST_WEEKDAY: usize = 104;
const LC_TIME_WIDE_ALTMON: usize = 123;
const LC_TIME_WIDE_ABALTMON: usize = 147;
const LC_TIME_ITEMS_WITH_ALTMON: usize = 159;

/// _NL_TIME_WEEK_1STDAY values GTK maps to a Sunday or Monday week origin.
const WEEK_ORIGIN_SUNDAY: u32 = 19_971_130;
const WEEK_ORIGIN_MONDAY: u32 = 19_971_201;
const C_FIRST_WEEKDAY: u8 = 1;
const C_DATE_FORMAT: &str = "%m/%d/%y";
const C_ABBREVIATED_DAYS: [&str; DAYS_PER_WEEK as usize] =
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const C_DAYS: [&str; DAYS_PER_WEEK as usize] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const C_ABBREVIATED_MONTHS: [&str; MONTHS_PER_YEAR as usize] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const C_MONTHS: [&str; MONTHS_PER_YEAR as usize] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

// GDate parsing: the locale probe date, the two-digit window start and the token limits.
const PARSE_PROBE_DAY: u32 = 4;
const PARSE_PROBE_MONTH: u32 = 7;
const PARSE_PROBE_YEAR: i64 = 1976;
const PARSE_PROBE_SHORT_YEAR: u64 = 76;
const PARSE_TWODIGIT_START_YEAR: u64 = 1930;
const PARSE_CENTURY: u64 = 100;
const PARSE_MAX_TEXT_BYTES: usize = 200;
const PARSE_NUMBER_DIGITS: usize = 10;
const PARSE_MAX_NUMBERS: usize = 4;
const PARSE_STORED_NUMBERS: usize = 3;
const PARSE_DATE_DIVISOR: u64 = 100;
const PARSE_MAX_YEAR: u64 = 8000;
const FORMAT_DAY_DIGITS: usize = 2;
const FORMAT_ORDINAL_DIGITS: usize = 3;

/// Proleptic Gregorian date: month 1..12 and day 1..31.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CivilDate {
    pub year: i64,
    pub month: u32,
    pub day: u32,
}

impl CivilDate {
    pub fn is_leap_year(year: i64) -> bool {
        year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
    }

    /// Days in a 1..12 month; zero for other months.
    pub fn month_length(year: i64, month: u32) -> u32 {
        match month {
            2 if Self::is_leap_year(year) => MONTH_LENGTHS[1] + 1,
            1..=MONTHS_PER_YEAR => MONTH_LENGTHS[month as usize - 1],
            _ => 0,
        }
    }

    pub fn is_valid(self) -> bool {
        self.day >= 1 && self.day <= Self::month_length(self.year, self.month)
    }

    /// Days since 1970-01-01 for a valid date.
    pub fn days_since_epoch(self) -> i64 {
        let year = self.year - i64::from(self.month <= 2);
        let era = year.div_euclid(CIVIL_ERA_YEARS);
        let year_of_era = year.rem_euclid(CIVIL_ERA_YEARS);
        let month = i64::from(self.month);
        let shifted = if month > 2 { month - 3 } else { month + 9 };
        let day_of_year = (CIVIL_MARCH_BASED_MONTHS * shifted + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era =
            year_of_era * CIVIL_YEAR_DAYS + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * CIVIL_ERA_DAYS + day_of_era - CIVIL_EPOCH_SHIFT
    }

    pub fn from_days_since_epoch(days: i64) -> Self {
        let shifted = days + CIVIL_EPOCH_SHIFT;
        let era = shifted.div_euclid(CIVIL_ERA_DAYS);
        let day_of_era = shifted.rem_euclid(CIVIL_ERA_DAYS);
        let year_of_era = (day_of_era - day_of_era / CIVIL_FOUR_YEAR_DAYS
            + day_of_era / CIVIL_CENTURY_DAYS
            - day_of_era / (CIVIL_ERA_DAYS - 1))
            / CIVIL_YEAR_DAYS;
        let day_of_year =
            day_of_era - (CIVIL_YEAR_DAYS * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index = (5 * day_of_year + 2) / CIVIL_MARCH_BASED_MONTHS;
        let day = day_of_year - (CIVIL_MARCH_BASED_MONTHS * month_index + 2) / 5 + 1;
        let month = if month_index < 10 {
            month_index + 3
        } else {
            month_index - 9
        };
        Self {
            year: year_of_era + era * CIVIL_ERA_YEARS + i64::from(month <= 2),
            month: month as u32,
            day: day as u32,
        }
    }

    /// Weekday with Sunday as 0.
    pub fn weekday(self) -> u32 {
        (self.days_since_epoch() + EPOCH_WEEKDAY).rem_euclid(i64::from(DAYS_PER_WEEK)) as u32
    }

    /// One-based ordinal day of the year.
    pub fn ordinal(self) -> u32 {
        let first = Self {
            month: 1,
            day: 1,
            ..self
        };
        (self.days_since_epoch() - first.days_since_epoch()) as u32 + 1
    }
}

/// Seconds since the Unix epoch, floored for clocks before 1970.
pub fn unix_now() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            let before = before.duration();
            let seconds = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            -seconds - i64::from(before.subsec_nanos() > 0)
        }
    }
}

/// g_date_time_new_now_local: today's date in the local time zone.
pub fn local_date_now() -> CivilDate {
    let now = unix_now();
    let local = now.saturating_add(i64::from(LocalTimeZone::local().offset_at(now)));
    CivilDate::from_days_since_epoch(local.div_euclid(SECONDS_PER_DAY))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PosixRuleDate {
    Julian(u32),
    ZeroBased(u32),
    MonthWeek { month: u32, week: u32, weekday: u32 },
}

/// A POSIX TZ transition: a date rule plus seconds after local midnight (may exceed a day).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PosixRule {
    date: PosixRuleDate,
    time: i64,
}

impl PosixRule {
    fn day(self, year: i64) -> i64 {
        let january = CivilDate {
            year,
            month: 1,
            day: 1,
        }
        .days_since_epoch();
        match self.date {
            PosixRuleDate::Julian(day) => {
                let leap = CivilDate::is_leap_year(year) && day >= FEBRUARY_LEAP_ORDINAL;
                january + i64::from(day) - 1 + i64::from(leap)
            }
            PosixRuleDate::ZeroBased(day) => january + i64::from(day),
            PosixRuleDate::MonthWeek {
                month,
                week,
                weekday,
            } => {
                let first = CivilDate {
                    year,
                    month,
                    day: 1,
                };
                let delta = (weekday + DAYS_PER_WEEK - first.weekday()) % DAYS_PER_WEEK;
                let mut day = 1 + delta + (week - 1) * DAYS_PER_WEEK;
                while day > CivilDate::month_length(year, month) {
                    day -= DAYS_PER_WEEK;
                }
                CivilDate { day, ..first }.days_since_epoch()
            }
        }
    }
}

/// A POSIX TZ value; offsets are seconds east of UTC (the TZ text counts west).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PosixTimeZone {
    standard: i32,
    daylight: Option<(i32, PosixRule, PosixRule)>,
}

struct PosixCursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl PosixCursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn done(&self) -> bool {
        self.at == self.bytes.len()
    }

    fn number(&mut self) -> Option<i64> {
        let start = self.at;
        while self.peek().is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        let digits = &self.bytes[start..self.at];
        if digits.is_empty() || digits.len() > POSIX_MAX_NUMBER_DIGITS {
            return None;
        }
        std::str::from_utf8(digits).ok()?.parse().ok()
    }

    fn name(&mut self) -> Option<()> {
        let start = self.at;
        let length = if self.eat(b'<') {
            while self
                .peek()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-'))
            {
                self.at += 1;
            }
            let length = self.at - start - 1;
            self.eat(b'>').then_some(length)?
        } else {
            while self.peek().is_some_and(|byte| byte.is_ascii_alphabetic()) {
                self.at += 1;
            }
            self.at - start
        };
        (length >= POSIX_MIN_NAME_BYTES).then_some(())
    }

    // [+-]hh[:mm[:ss]] in seconds, with the sign as written.
    fn offset(&mut self, max_hours: i64) -> Option<i64> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };
        let hours = self.number()?;
        if hours > max_hours {
            return None;
        }
        let mut seconds = hours * SECONDS_PER_HOUR;
        for unit in [SECONDS_PER_MINUTE, 1] {
            if !self.eat(b':') {
                break;
            }
            let value = self.number()?;
            if value >= SECONDS_PER_MINUTE {
                return None;
            }
            seconds += value * unit;
        }
        Some(sign * seconds)
    }

    fn rule(&mut self) -> Option<PosixRule> {
        let date = if self.eat(b'J') {
            let day = u32::try_from(self.number()?).ok()?;
            (1..=POSIX_MAX_JULIAN_DAY)
                .contains(&day)
                .then_some(PosixRuleDate::Julian(day))?
        } else if self.eat(b'M') {
            let month = u32::try_from(self.number()?).ok()?;
            self.eat(b'.').then_some(())?;
            let week = u32::try_from(self.number()?).ok()?;
            self.eat(b'.').then_some(())?;
            let weekday = u32::try_from(self.number()?).ok()?;
            let valid = (1..=MONTHS_PER_YEAR).contains(&month)
                && (1..=POSIX_LAST_WEEK).contains(&week)
                && weekday < DAYS_PER_WEEK;
            valid.then_some(PosixRuleDate::MonthWeek {
                month,
                week,
                weekday,
            })?
        } else {
            let day = u32::try_from(self.number()?).ok()?;
            (day <= POSIX_MAX_JULIAN_DAY).then_some(PosixRuleDate::ZeroBased(day))?
        };
        let time = if self.eat(b'/') {
            self.offset(POSIX_MAX_RULE_HOURS)?
        } else {
            POSIX_DEFAULT_RULE_TIME
        };
        Some(PosixRule { date, time })
    }
}

impl PosixTimeZone {
    /// std offset [dst [offset] [,start[/time],end[/time]]]; missing rules use the US default.
    fn parse(text: &str) -> Option<Self> {
        let mut cursor = PosixCursor {
            bytes: text.as_bytes(),
            at: 0,
        };
        cursor.name()?;
        let standard = -cursor.offset(POSIX_MAX_OFFSET_HOURS)?;
        if cursor.done() {
            return Some(Self {
                standard: i32::try_from(standard).ok()?,
                daylight: None,
            });
        }
        cursor.name()?;
        let daylight = match cursor.peek() {
            Some(byte) if byte.is_ascii_digit() || matches!(byte, b'+' | b'-') => {
                -cursor.offset(POSIX_MAX_OFFSET_HOURS)?
            }
            _ => standard + SECONDS_PER_HOUR,
        };
        let mut rules = if cursor.done() {
            PosixCursor {
                bytes: POSIX_DEFAULT_RULES.as_bytes(),
                at: 0,
            }
        } else {
            cursor.eat(b',').then_some(())?;
            cursor
        };
        let start = rules.rule()?;
        rules.eat(b',').then_some(())?;
        let end = rules.rule()?;
        if !rules.done() {
            return None;
        }
        Some(Self {
            standard: i32::try_from(standard).ok()?,
            daylight: Some((i32::try_from(daylight).ok()?, start, end)),
        })
    }

    // Start is given in standard local time, end in daylight local time; southern
    // hemisphere rules (end before start) keep daylight time across the year boundary.
    fn offset_at(&self, seconds: i64) -> i32 {
        let Some((daylight, start, end)) = self.daylight else {
            return self.standard;
        };
        let local = seconds.saturating_add(i64::from(self.standard));
        let year = CivilDate::from_days_since_epoch(local.div_euclid(SECONDS_PER_DAY)).year;
        let begin = start.day(year) * SECONDS_PER_DAY + start.time - i64::from(self.standard);
        let finish = end.day(year) * SECONDS_PER_DAY + end.time - i64::from(daylight);
        let inside = if begin < finish {
            seconds >= begin && seconds < finish
        } else {
            seconds < finish || seconds >= begin
        };
        if inside { daylight } else { self.standard }
    }
}

/// GLib's local zone: TZif transitions (time type 0 before the first one) and, after the
/// last transition or without any, the POSIX footer or TZ rule. Offsets are seconds east.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalTimeZone {
    transitions: Vec<(i64, i32)>,
    initial: i32,
    rule: Option<PosixTimeZone>,
}

impl LocalTimeZone {
    pub fn utc() -> Self {
        Self {
            transitions: Vec::new(),
            initial: 0,
            rule: None,
        }
    }

    /// g_time_zone_new_local: the TZ environment identifier, else /etc/localtime.
    pub fn local() -> Self {
        match std::env::var(TZ_ENVIRONMENT) {
            Ok(identifier) => Self::from_identifier(Some(&identifier)),
            Err(std::env::VarError::NotUnicode(_)) => Self::utc(),
            Err(std::env::VarError::NotPresent) => Self::from_identifier(None),
        }
    }

    /// g_time_zone_new_identifier on Unix: "UTC", a zoneinfo file (absolute, or under TZDIR or
    /// /usr/share/zoneinfo, a leading colon ignored), then a POSIX TZ string; else UTC.
    pub fn from_identifier(identifier: Option<&str>) -> Self {
        if identifier == Some(UTC_IDENTIFIER) {
            return Self::utc();
        }
        let path = match identifier {
            None => PathBuf::from(LOCALTIME_FILE),
            Some(name) => {
                let name = name.strip_prefix(':').unwrap_or(name);
                if Path::new(name).is_absolute() {
                    PathBuf::from(name)
                } else {
                    let directory = std::env::var_os(TZDIR_ENVIRONMENT)
                        .map_or_else(|| PathBuf::from(ZONEINFO_DIRECTORY), PathBuf::from);
                    directory.join(name)
                }
            }
        };
        if let Some(zone) = read_limited(&path, TZIF_MAX_BYTES).and_then(|bytes| parse_tzif(&bytes))
        {
            return zone;
        }
        match identifier.and_then(PosixTimeZone::parse) {
            Some(rule) => Self {
                transitions: Vec::new(),
                initial: rule.standard,
                rule: Some(rule),
            },
            None => Self::utc(),
        }
    }

    /// The UTC offset in seconds east at a Unix time.
    pub fn offset_at(&self, seconds: i64) -> i32 {
        let after_table = self
            .transitions
            .last()
            .is_none_or(|(last, _)| seconds >= *last);
        if let Some(rule) = self.rule.filter(|_| after_table) {
            return rule.offset_at(seconds);
        }
        match self.transitions.partition_point(|(at, _)| *at <= seconds) {
            0 => self.initial,
            index => self.transitions[index - 1].1,
        }
    }
}

fn read_limited(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit).read_to_end(&mut bytes))
        .ok()?;
    Some(bytes)
}

fn tzif_counts(header: &[u8]) -> Option<[usize; 6]> {
    if header.get(..TZIF_MAGIC.len())? != TZIF_MAGIC {
        return None;
    }
    let mut counts = [0; 6];
    for (index, count) in counts.iter_mut().enumerate() {
        let at = TZIF_COUNTS_OFFSET + index * WORD_BYTES;
        *count = u32::from_be_bytes(header.get(at..at + WORD_BYTES)?.try_into().ok()?) as usize;
    }
    Some(counts)
}

// Counts are isut, isstd, leap, time, type and char; the block holds them in reverse order.
fn tzif_block_len(counts: [usize; 6], time_bytes: usize) -> usize {
    let [isut, isstd, leap, time, kind, chars] = counts;
    time * time_bytes
        + time
        + kind * TZIF_TTINFO_BYTES
        + chars
        + leap * (time_bytes + TZIF_LEAP_CORRECTION_BYTES)
        + isstd
        + isut
}

// RFC 8536: version 2+ files repeat the data with 64-bit times, then a newline-framed footer.
fn parse_tzif(bytes: &[u8]) -> Option<LocalTimeZone> {
    let v1 = tzif_counts(bytes)?;
    let v1_len = tzif_block_len(v1, TZIF_V1_TIME_BYTES);
    let version = *bytes.get(TZIF_VERSION_OFFSET)?;
    let (start, counts, time_bytes) = if version >= b'2' {
        let header = bytes.get(TZIF_HEADER_BYTES + v1_len..)?;
        (
            TZIF_HEADER_BYTES * 2 + v1_len,
            tzif_counts(header)?,
            TZIF_V2_TIME_BYTES,
        )
    } else {
        (TZIF_HEADER_BYTES, v1, TZIF_V1_TIME_BYTES)
    };
    let [_, _, _, time_count, type_count, _] = counts;
    let block_len = tzif_block_len(counts, time_bytes);
    let data = bytes.get(start..start + block_len)?;
    let types_at = time_count * time_bytes;
    let infos_at = types_at + time_count;
    let offset_of = |index: usize| -> Option<i32> {
        let at = infos_at + index * TZIF_TTINFO_BYTES;
        Some(i32::from_be_bytes(
            data.get(at..at + WORD_BYTES)?.try_into().ok()?,
        ))
    };
    let mut transitions = Vec::with_capacity(time_count);
    for index in 0..time_count {
        let raw = data.get(index * time_bytes..(index + 1) * time_bytes)?;
        let at = if time_bytes == TZIF_V2_TIME_BYTES {
            i64::from_be_bytes(raw.try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(raw.try_into().ok()?))
        };
        let kind = usize::from(*data.get(types_at + index)?);
        if kind >= type_count {
            return None;
        }
        transitions.push((at, offset_of(kind)?));
    }
    let rule = if version >= b'2' {
        let footer = bytes.get(start + block_len..)?;
        let footer = footer.strip_prefix(b"\n")?;
        let end = footer.iter().position(|byte| *byte == b'\n')?;
        std::str::from_utf8(&footer[..end])
            .ok()
            .filter(|text| !text.is_empty())
            .and_then(PosixTimeZone::parse)
    } else {
        None
    };
    Some(LocalTimeZone {
        transitions,
        initial: if type_count > 0 { offset_of(0)? } else { 0 },
        rule,
    })
}

/// The LC_TIME values GTK's calendar and GDate read through strftime and nl_langinfo: names
/// are Sunday- and January-first, standalone months serve %OB, date_format is D_FMT (%x).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocaleTime {
    pub abbreviated_days: [String; DAYS_PER_WEEK as usize],
    pub days: [String; DAYS_PER_WEEK as usize],
    pub abbreviated_months: [String; MONTHS_PER_YEAR as usize],
    pub months: [String; MONTHS_PER_YEAR as usize],
    pub standalone_abbreviated_months: [String; MONTHS_PER_YEAR as usize],
    pub standalone_months: [String; MONTHS_PER_YEAR as usize],
    pub date_format: String,
    pub week_origin: u32,
    pub first_weekday: u8,
}

impl Default for LocaleTime {
    fn default() -> Self {
        Self::c_locale()
    }
}

fn names<const N: usize>(source: [&str; N]) -> [String; N] {
    source.map(str::to_owned)
}

impl LocaleTime {
    /// glibc's built-in C LC_TIME.
    pub fn c_locale() -> Self {
        Self {
            abbreviated_days: names(C_ABBREVIATED_DAYS),
            days: names(C_DAYS),
            abbreviated_months: names(C_ABBREVIATED_MONTHS),
            months: names(C_MONTHS),
            standalone_abbreviated_months: names(C_ABBREVIATED_MONTHS),
            standalone_months: names(C_MONTHS),
            date_format: C_DATE_FORMAT.to_owned(),
            week_origin: WEEK_ORIGIN_SUNDAY,
            first_weekday: C_FIRST_WEEKDAY,
        }
    }

    /// Whether setlocale(LC_ALL, "") would install the environment locale: every category's
    /// locale (LC_ALL, the category variable, then LANG) is C, POSIX or loadable.
    pub fn environment_locale_loads() -> bool {
        let search = LocaleSearch::from_environment();
        LOCALE_CATEGORIES.iter().all(|(category, name)| {
            let locale = environment_locale(name);
            locale == C_LOCALE
                || locale == POSIX_LOCALE
                || search.locate(*category, name, &locale).is_some()
        })
    }

    /// The LC_TIME that setlocale(LC_ALL, "") installs: LC_ALL, LC_TIME, then LANG, with the C
    /// locale when any category of the environment locale cannot be loaded.
    pub fn from_environment() -> Self {
        let search = LocaleSearch::from_environment();
        let mut time = None;
        for (category, name) in LOCALE_CATEGORIES {
            let locale = environment_locale(name);
            if locale == C_LOCALE || locale == POSIX_LOCALE {
                continue;
            }
            let Some(source) = search.locate(category, name, &locale) else {
                return Self::c_locale();
            };
            if category == LC_TIME_CATEGORY {
                time = Some(source);
            }
        }
        time.and_then(|source| search.read(&source))
            .and_then(|blob| parse_lc_time(&blob))
            .unwrap_or_else(Self::c_locale)
    }

    /// gtk_calendar_init: (week_1stday + first_weekday - 1) % 7 with Sunday as 0; an unknown
    /// _NL_TIME_WEEK_1STDAY counts as a Sunday origin, as after GTK's warning.
    pub fn week_start(&self) -> u32 {
        let origin = i64::from(self.week_origin == WEEK_ORIGIN_MONDAY);
        let first = i64::from(self.first_weekday);
        (origin + first - 1).rem_euclid(i64::from(DAYS_PER_WEEK)) as u32
    }

    /// g_date_strftime for a midnight date: GNU flags (- _ 0 ^), widths, E/O modifiers and the
    /// date conversions; unknown conversions are copied literally.
    pub fn format_date(&self, format: &str, date: CivilDate) -> String {
        let mut output = String::new();
        let mut chars = format.chars().peekable();
        while let Some(character) = chars.next() {
            if character != '%' {
                output.push(character);
                continue;
            }
            let mut sequence = String::from('%');
            let mut pad = None;
            let mut upper = false;
            while let Some(flag) = chars.next_if(|flag| matches!(flag, '-' | '_' | '0' | '^' | '#'))
            {
                sequence.push(flag);
                match flag {
                    '-' => pad = Some(None),
                    '_' => pad = Some(Some(' ')),
                    '0' => pad = Some(Some('0')),
                    '^' => upper = true,
                    _ => {}
                }
            }
            let mut width = None;
            while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                sequence.push(digit);
                let value = digit.to_digit(10).unwrap_or(0) as usize;
                width = Some(width.unwrap_or(0) * 10 + value);
            }
            let alternative = match chars.next_if(|modifier| matches!(modifier, 'E' | 'O')) {
                Some(modifier) => {
                    sequence.push(modifier);
                    modifier == 'O'
                }
                None => false,
            };
            let Some(conversion) = chars.next() else {
                output.push_str(&sequence);
                break;
            };
            let text = match self.conversion(conversion, alternative, date) {
                Some(FormattedField::Text(text)) => pad_field(text, width, pad.flatten(), None),
                Some(FormattedField::Number(value, digits, fill)) => {
                    let fill = pad.unwrap_or(Some(fill));
                    let width = width.or(fill.map(|_| digits));
                    pad_field(value.to_string(), width, fill, Some(digits))
                }
                None => {
                    sequence.push(conversion);
                    sequence
                }
            };
            if upper {
                output.push_str(&text.to_uppercase());
            } else {
                output.push_str(&text);
            }
        }
        output
    }

    fn conversion(
        &self,
        conversion: char,
        alternative: bool,
        date: CivilDate,
    ) -> Option<FormattedField> {
        let weekday = date.weekday() as usize;
        let month = date.month as usize - 1;
        let text = |value: &str| Some(FormattedField::Text(value.to_owned()));
        let number = |value: i64, digits: usize, fill: char| {
            Some(FormattedField::Number(value, digits, fill))
        };
        match conversion {
            'a' => text(&self.abbreviated_days[weekday]),
            'A' => text(&self.days[weekday]),
            'b' | 'h' if alternative => text(&self.standalone_abbreviated_months[month]),
            'b' | 'h' => text(&self.abbreviated_months[month]),
            'B' if alternative => text(&self.standalone_months[month]),
            'B' => text(&self.months[month]),
            'd' => number(date.day.into(), FORMAT_DAY_DIGITS, '0'),
            'e' => number(date.day.into(), FORMAT_DAY_DIGITS, ' '),
            'm' => number(date.month.into(), FORMAT_DAY_DIGITS, '0'),
            'y' => number(date.year.rem_euclid(100), FORMAT_DAY_DIGITS, '0'),
            'C' => number(date.year.div_euclid(100), FORMAT_DAY_DIGITS, '0'),
            'Y' => number(date.year, 1, '0'),
            'j' => number(date.ordinal().into(), FORMAT_ORDINAL_DIGITS, '0'),
            'u' => number(((weekday + 6) % 7 + 1) as i64, 1, '0'),
            'w' => number(weekday as i64, 1, '0'),
            'H' | 'M' | 'S' => number(0, FORMAT_DAY_DIGITS, '0'),
            'D' => text(&self.format_date("%m/%d/%y", date)),
            'F' => text(&self.format_date("%Y-%m-%d", date)),
            'x' => text(&self.format_date(&self.date_format, date)),
            'n' => text("\n"),
            't' => text("\t"),
            '%' => text("%"),
            _ => None,
        }
    }

    /// g_date_set_parse: numbers in the order %x gives 4 July 1976, month names, yyyymmdd and
    /// two-digit years from 1930; only a valid date before year 8000 is returned.
    pub fn parse_date(&self, text: &str) -> Option<CivilDate> {
        if text.is_empty() || text.len() > PARSE_MAX_TEXT_BYTES {
            return None;
        }
        let probe = CivilDate {
            year: PARSE_PROBE_YEAR,
            month: PARSE_PROBE_MONTH,
            day: PARSE_PROBE_DAY,
        };
        let probe = self.tokens(&self.format_date("%x", probe), false);
        let mut order = [DateField::Day, DateField::Month, DateField::Year];
        let mut twodigit = false;
        let mut era_adjust = 0i64;
        for (slot, value) in order.iter_mut().zip(probe.numbers.iter().take(probe.count)) {
            *slot = match *value {
                value if value == u64::from(PARSE_PROBE_MONTH) => DateField::Month,
                value if value == u64::from(PARSE_PROBE_DAY) => DateField::Day,
                PARSE_PROBE_SHORT_YEAR => {
                    twodigit = true;
                    DateField::Year
                }
                value if value == PARSE_PROBE_YEAR as u64 => DateField::Year,
                value => {
                    era_adjust = PARSE_PROBE_YEAR - value as i64;
                    DateField::Year
                }
            };
        }
        let convert = |year: u64| {
            if twodigit && year < PARSE_CENTURY {
                let two = PARSE_TWODIGIT_START_YEAR % PARSE_CENTURY;
                let century = PARSE_TWODIGIT_START_YEAR / PARSE_CENTURY * PARSE_CENTURY;
                if year < two {
                    century + PARSE_CENTURY + year
                } else {
                    century + year
                }
            } else {
                year
            }
        };
        let tokens = self.tokens(text, true);
        let n = tokens.numbers;
        let (mut day, mut month, mut year) = (0u64, 0u64, 0u64);
        match tokens.count {
            PARSE_MAX_NUMBERS => return None,
            2 | 3 => {
                let (mut index, mut field) = (0, 0);
                while index < tokens.count && field < order.len() {
                    match order[field] {
                        DateField::Month if tokens.count == 2 && tokens.month.is_some() => {
                            month = tokens.month.unwrap_or(0);
                            field += 1;
                            continue;
                        }
                        DateField::Month => month = n[index],
                        DateField::Day if tokens.count == 2 && tokens.month.is_none() => {
                            day = 1;
                            field += 1;
                            continue;
                        }
                        DateField::Day => day = n[index],
                        DateField::Year => {
                            let adjusted = n[index] as i64 + era_adjust;
                            year = convert(u64::try_from(adjusted).unwrap_or(0));
                        }
                    }
                    index += 1;
                    field += 1;
                }
                if tokens.count == 3 && !valid_dmy(day, month, year) {
                    (year, month, day) = (n[0], n[1], n[2]);
                    if twodigit && year < PARSE_CENTURY {
                        year = 0;
                    }
                } else if tokens.count == 2 && month == 0 {
                    month = tokens.month.unwrap_or(0);
                }
            }
            1 => match tokens.month {
                Some(name) => (month, day, year) = (name, 1, n[0]),
                None => {
                    month = (n[0] / PARSE_DATE_DIVISOR) % PARSE_DATE_DIVISOR;
                    day = n[0] % PARSE_DATE_DIVISOR;
                    year = convert(n[0] / (PARSE_DATE_DIVISOR * PARSE_DATE_DIVISOR));
                }
            },
            _ => {}
        }
        (year < PARSE_MAX_YEAR && valid_dmy(day, month, year)).then(|| CivilDate {
            year: year as i64,
            month: month as u32,
            day: day as u32,
        })
    }

    // g_date_fill_parse_tokens: digit runs of at most ten digits, each followed by one skipped
    // byte; the first casefolded NFKC month name (long, standalone, short, short standalone).
    fn tokens(&self, text: &str, months: bool) -> ParseTokens {
        let bytes = text.as_bytes();
        let mut tokens = ParseTokens {
            count: 0,
            numbers: [0; PARSE_STORED_NUMBERS],
            month: None,
        };
        let mut at = 0;
        while at < bytes.len() && tokens.count < PARSE_MAX_NUMBERS {
            let start = at;
            while at < bytes.len() && bytes[at].is_ascii_digit() && at - start < PARSE_NUMBER_DIGITS
            {
                at += 1;
            }
            if at > start {
                if let Some(slot) = tokens.numbers.get_mut(tokens.count) {
                    *slot = text[start..at].parse().unwrap_or(0);
                }
                tokens.count += 1;
            }
            if at >= bytes.len() {
                break;
            }
            at += 1;
        }
        if months && tokens.count < PARSE_STORED_NUMBERS {
            let folded = |name: &str| normalize(&full_casefold(name), NormalizationForm::Nfkc);
            let haystack = folded(text);
            tokens.month = (0..MONTHS_PER_YEAR as usize).find_map(|index| {
                [
                    &self.months[index],
                    &self.standalone_months[index],
                    &self.abbreviated_months[index],
                    &self.standalone_abbreviated_months[index],
                ]
                .into_iter()
                .filter(|name| !name.is_empty())
                .any(|name| haystack.contains(&folded(name)))
                .then_some(index as u64 + 1)
            });
        }
        tokens
    }
}

enum FormattedField {
    Text(String),
    Number(i64, usize, char),
}

// Width pads on the left with the fill; a None fill (the - flag) never pads numbers.
fn pad_field(
    text: String,
    width: Option<usize>,
    fill: Option<char>,
    digits: Option<usize>,
) -> String {
    let width = match (fill, digits) {
        (None, Some(_)) => 0,
        _ => width.unwrap_or(0),
    };
    let fill = fill.unwrap_or(' ');
    let length = text.chars().count();
    if length >= width {
        return text;
    }
    let negative = fill == '0' && text.starts_with('-');
    let digits_text = if negative { &text[1..] } else { &text[..] };
    let mut padded = String::with_capacity(width);
    if negative {
        padded.push('-');
    }
    padded.extend(std::iter::repeat_n(fill, width - length));
    padded.push_str(digits_text);
    padded
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DateField {
    Day,
    Month,
    Year,
}

struct ParseTokens {
    count: usize,
    numbers: [u64; PARSE_STORED_NUMBERS],
    month: Option<u64>,
}

fn valid_dmy(day: u64, month: u64, year: u64) -> bool {
    let (Ok(day), Ok(month), Ok(year)) = (
        u32::try_from(day),
        u32::try_from(month),
        i64::try_from(year),
    ) else {
        return false;
    };
    year >= 1 && year <= i64::from(u16::MAX) && CivilDate { year, month, day }.is_valid()
}

/// glibc's environment rule for one category; empty values are skipped.
fn environment_locale(category: &str) -> String {
    [LC_ALL_ENVIRONMENT, category, LANG_ENVIRONMENT]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .map_or_else(
            || C_LOCALE.to_owned(),
            |value| value.to_string_lossy().into_owned(),
        )
}

// glibc valid_locale_name: bounded, no traversal, and slashes only in absolute names.
fn valid_locale_name(name: &str) -> bool {
    name.len() <= LOCALE_NAME_MAX_BYTES
        && !name.contains("/../")
        && name != ".."
        && !name.starts_with("../")
        && !name.ends_with("/..")
        && (!name.contains('/') || name.starts_with('/'))
}

// _nl_normalize_codeset: lowercase alphanumerics, "iso" before an all-digit codeset.
fn normalize_codeset(codeset: &str) -> String {
    let kept: String = codeset
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect();
    if kept.chars().all(|character| character.is_ascii_digit()) {
        format!("{NAMED_CODESET_PREFIX}{kept}")
    } else {
        kept
    }
}

/// language[_territory][.codeset][@modifier] parts of a locale name.
struct LocaleNameParts<'a> {
    language: &'a str,
    territory: Option<&'a str>,
    codeset: Option<&'a str>,
    modifier: Option<&'a str>,
}

impl<'a> LocaleNameParts<'a> {
    fn split(name: &'a str) -> Self {
        let (rest, modifier) = match name.split_once('@') {
            Some((rest, modifier)) => (rest, Some(modifier)),
            None => (name, None),
        };
        let (rest, codeset) = match rest.split_once('.') {
            Some((rest, codeset)) => (rest, Some(codeset).filter(|codeset| !codeset.is_empty())),
            None => (rest, None),
        };
        let (language, territory) = match rest.split_once('_') {
            Some((language, territory)) => (language, Some(territory)),
            None => (rest, None),
        };
        Self {
            language,
            territory,
            codeset,
            modifier,
        }
    }

    fn join(&self, territory: bool, codeset: Option<&str>, modifier: bool) -> String {
        let mut name = self.language.to_owned();
        if let Some(value) = self.territory.filter(|_| territory) {
            name.push('_');
            name.push_str(value);
        }
        if let Some(value) = codeset {
            name.push('.');
            name.push_str(value);
        }
        if let Some(value) = self.modifier.filter(|_| modifier) {
            name.push('@');
            name.push_str(value);
        }
        name
    }

    // _nl_make_l10nflist order: the modifier, territory, codeset and normalized-codeset bits
    // count down from the full mask; a codeset and its normalized form never combine.
    fn variants(&self) -> Vec<String> {
        let normalized = self
            .codeset
            .map(normalize_codeset)
            .filter(|normalized| Some(normalized.as_str()) != self.codeset);
        let mask = u8::from(normalized.is_some())
            | u8::from(self.codeset.is_some()) << 1
            | u8::from(self.territory.is_some()) << 2
            | u8::from(self.modifier.is_some()) << 3;
        (0..=mask)
            .rev()
            .filter(|bits| bits & !mask == 0 && bits & 0b11 != 0b11)
            .map(|bits| {
                let codeset = match bits & 0b11 {
                    0b10 => self.codeset,
                    0b01 => normalized.as_deref(),
                    _ => None,
                };
                self.join(bits & 0b100 != 0, codeset, bits & 0b1000 != 0)
            })
            .collect()
    }
}

/// Where one category of a locale lives: an archive record or a compiled category file.
enum LocaleSource {
    Archive { offset: u64, length: usize },
    File(PathBuf),
}

/// glibc's search state: LOCPATH directories (which bypass the archive) or the default
/// archive and directory, plus the alias table.
struct LocaleSearch {
    directories: Vec<PathBuf>,
    use_archive: bool,
    aliases: Option<crate::localization::LocaleAliases>,
}

impl LocaleSearch {
    fn from_environment() -> Self {
        let locpath = std::env::var_os(LOCPATH_ENVIRONMENT).filter(|value| !value.is_empty());
        let directories = match &locpath {
            Some(value) => std::env::split_paths(value)
                .filter(|path| !path.as_os_str().is_empty())
                .collect(),
            None => vec![PathBuf::from(LOCALE_DIRECTORY)],
        };
        let aliases = read_limited(Path::new(LOCALE_ALIAS_FILE), LOCALE_ALIAS_MAX_BYTES)
            .map(|bytes| crate::localization::LocaleAliases::from_bytes(&bytes));
        Self {
            directories,
            use_archive: locpath.is_none(),
            aliases,
        }
    }

    fn expand_alias(&self, name: &str) -> Option<String> {
        let value = self.aliases.as_ref()?.expand(name.as_bytes())?;
        String::from_utf8(value.to_vec()).ok()
    }

    // _nl_find_locale: archive by name, archive by alias, then the directory variants.
    fn locate(&self, category: u32, category_name: &str, name: &str) -> Option<LocaleSource> {
        if !valid_locale_name(name) {
            return None;
        }
        if name.starts_with('/') {
            return category_file(Path::new(name), category_name).map(LocaleSource::File);
        }
        let alias = self.expand_alias(name);
        if self.use_archive {
            for candidate in std::iter::once(name).chain(alias.as_deref()) {
                if let Some(source) = archive_lookup(category, candidate) {
                    return Some(source);
                }
            }
        }
        let resolved = alias.as_deref().unwrap_or(name);
        for variant in LocaleNameParts::split(resolved).variants() {
            for directory in &self.directories {
                if let Some(path) = category_file(&directory.join(&variant), category_name) {
                    return Some(LocaleSource::File(path));
                }
            }
        }
        None
    }

    fn read(&self, source: &LocaleSource) -> Option<Vec<u8>> {
        match source {
            LocaleSource::File(path) => read_limited(path, LC_TIME_MAX_FILE_BYTES),
            LocaleSource::Archive { offset, length } => {
                let mut file = File::open(LOCALE_ARCHIVE).ok()?;
                read_at(&mut file, *offset, *length)
            }
        }
    }
}

// A category file, or the SYS_ file inside a category directory as glibc loads it.
fn category_file(locale: &Path, category_name: &str) -> Option<PathBuf> {
    let path = locale.join(category_name);
    let metadata = std::fs::metadata(&path).ok()?;
    if metadata.is_dir() {
        let inner = path.join(format!("{DIRECTORY_CATEGORY_PREFIX}{category_name}"));
        return std::fs::metadata(&inner)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|_| inner);
    }
    metadata.is_file().then_some(path)
}

fn read_at(file: &mut File, offset: u64, length: usize) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn native_word(bytes: &[u8], index: usize) -> Option<u32> {
    let at = index.checked_mul(WORD_BYTES)?;
    Some(u32::from_ne_bytes(
        bytes.get(at..at + WORD_BYTES)?.try_into().ok()?,
    ))
}

// _nl_load_locale_from_archive: the codeset is normalized first, then the name table is
// matched exactly; the record slot of the category gives the data range.
fn archive_lookup(category: u32, name: &str) -> Option<LocaleSource> {
    let parts = LocaleNameParts::split(name);
    let normalized = parts.codeset.map(normalize_codeset);
    let name = parts.join(true, normalized.as_deref(), true);
    let mut file = File::open(LOCALE_ARCHIVE).ok()?;
    let header = read_at(&mut file, 0, ARCHIVE_HEADER_WORDS * WORD_BYTES)?;
    if native_word(&header, 0)? != ARCHIVE_MAGIC {
        return None;
    }
    let table_offset = u64::from(native_word(&header, ARCHIVE_NAMEHASH_OFFSET)?);
    let table_size = native_word(&header, ARCHIVE_NAMEHASH_SIZE)? as usize;
    let strings_offset = native_word(&header, ARCHIVE_STRING_OFFSET)? as usize;
    let strings_used = native_word(&header, ARCHIVE_STRING_USED)? as usize;
    let table_bytes = table_size.checked_mul(ARCHIVE_NAMEHASH_ENTRY_WORDS * WORD_BYTES)?;
    if table_bytes > ARCHIVE_MAX_TABLE_BYTES || strings_used > ARCHIVE_MAX_TABLE_BYTES {
        return None;
    }
    let table = read_at(&mut file, table_offset, table_bytes)?;
    let strings = read_at(&mut file, strings_offset as u64, strings_used)?;
    let record = (0..table_size).find_map(|entry| {
        let base = entry * ARCHIVE_NAMEHASH_ENTRY_WORDS;
        let name_offset = native_word(&table, base + 1)? as usize;
        let record_offset = native_word(&table, base + 2)?;
        let relative = name_offset.checked_sub(strings_offset)?;
        let tail = strings.get(relative..)?;
        let end = tail.iter().position(|byte| *byte == 0)?;
        (name_offset != 0 && &tail[..end] == name.as_bytes()).then_some(record_offset)
    })?;
    let slots = read_at(
        &mut file,
        u64::from(record),
        (1 + ARCHIVE_CATEGORY_SLOTS * 2) * WORD_BYTES,
    )?;
    let slot = 1 + category as usize * 2;
    let offset = u64::from(native_word(&slots, slot)?);
    let length = native_word(&slots, slot + 1)? as usize;
    (length > 0 && length <= ARCHIVE_MAX_CATEGORY_BYTES)
        .then_some(LocaleSource::Archive { offset, length })
}

// A compiled category: magic, item count, then one byte offset per item. Wide strings are
// native-endian UCS-4 terminated by zero; week words and bytes sit at their offsets.
fn parse_lc_time(blob: &[u8]) -> Option<LocaleTime> {
    if native_word(blob, 0)? != LOCALE_MAGIC_BASE ^ LC_TIME_CATEGORY {
        return None;
    }
    let count = native_word(blob, 1)? as usize;
    let offset = |item: usize| -> Option<usize> {
        (item < count).then_some(())?;
        Some(native_word(blob, 2 + item)? as usize)
    };
    let wide = |item: usize| -> Option<String> {
        let start = offset(item)?;
        let mut text = String::new();
        for scalar in blob.get(start..)?.chunks_exact(WORD_BYTES) {
            let value = u32::from_ne_bytes(scalar.try_into().ok()?);
            if value == 0 {
                return Some(text);
            }
            text.push(char::from_u32(value)?);
        }
        None
    };
    let table = |first: usize| -> Option<[String; MONTHS_PER_YEAR as usize]> {
        let mut values: [String; MONTHS_PER_YEAR as usize] = Default::default();
        for (index, value) in values.iter_mut().enumerate() {
            *value = wide(first + index)?;
        }
        Some(values)
    };
    let mut abbreviated_days: [String; DAYS_PER_WEEK as usize] = Default::default();
    let mut days: [String; DAYS_PER_WEEK as usize] = Default::default();
    for index in 0..DAYS_PER_WEEK as usize {
        abbreviated_days[index] = wide(LC_TIME_WIDE_ABDAY + index)?;
        days[index] = wide(LC_TIME_WIDE_DAY + index)?;
    }
    let abbreviated_months = table(LC_TIME_WIDE_ABMON)?;
    let months = table(LC_TIME_WIDE_MON)?;
    let (standalone_abbreviated_months, standalone_months) = if count >= LC_TIME_ITEMS_WITH_ALTMON {
        (table(LC_TIME_WIDE_ABALTMON)?, table(LC_TIME_WIDE_ALTMON)?)
    } else {
        (abbreviated_months.clone(), months.clone())
    };
    let origin_at = offset(LC_TIME_WEEK_1STDAY)?;
    let week_origin = u32::from_ne_bytes(
        blob.get(origin_at..origin_at + WORD_BYTES)?
            .try_into()
            .ok()?,
    );
    let first_weekday = *blob.get(offset(LC_TIME_FIRST_WEEKDAY)?)?;
    Some(LocaleTime {
        abbreviated_days,
        days,
        abbreviated_months,
        months,
        standalone_abbreviated_months,
        standalone_months,
        date_format: wide(LC_TIME_WIDE_D_FMT)?,
        week_origin,
        first_weekday,
    })
}
