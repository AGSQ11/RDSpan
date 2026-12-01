//! Time zone redirection data equal to what mstsc.exe sends (TS_TIME_ZONE_INFORMATION,
//! MS-RDPBCGR 2.2.1.11.1.1.1.1).
//!
//! mstsc sends the *base* bias of the Windows zone (UTC = local + Bias, minutes), the
//! Windows zone's English names ("W. Europe Standard Time" / "W. Europe Daylight Time")
//! and the two yearly transition rules in SYSTEMTIME "week of month" form (wYear 0,
//! wDay 1..5 with 5 = last). The server follows DST on its own from those rules, and
//! with the "redirect time zone" policy it looks the zone up by name.
//!
//! This module rebuilds the same data on Linux:
//! * IANA zone -> Windows zone id: static table generated from Unicode CLDR
//!   `windowsZones.xml` plus tzdata link aliases (`tools/gen_windows_zones.py`);
//! * offsets and DST rules: parsed from the system TZif file (v2/v3 64-bit block and
//!   POSIX TZ footer), std only.

mod windows_zones;

use std::path::{Path, PathBuf};

use ironrdp_pdu::rdp::client_info::{
    DayOfWeek, DayOfWeekOccurrence, Month, OptionalSystemTime, SystemTime, TimezoneInfo,
};

/// Maximum UTF-16 units in a TS_TIME_ZONE_INFORMATION name (32 including the terminator).
const NAME_MAX_UNITS: usize = 31;

/// Windows zone id for an IANA zone name (`Europe/Berlin` -> `W. Europe Standard Time`).
pub fn windows_zone_id(iana: &str) -> Option<&'static str> {
    let t = windows_zones::IANA_TO_WINDOWS;
    t.binary_search_by_key(&iana, |&(k, _)| k)
        .ok()
        .map(|i| t[i].1)
}

/// Number of entries in the IANA -> Windows table.
pub fn table_len() -> usize {
    windows_zones::IANA_TO_WINDOWS.len()
}

/// Daylight display name for a Windows zone id: `Standard` becomes `Daylight`
/// (`Romance Standard Time` -> `Romance Daylight Time`); ids without the word (`UTC`,
/// `UTC+12`) are used unchanged, as in the Windows registry.
pub fn daylight_name(standard_id: &str) -> String {
    standard_id.replacen("Standard", "Daylight", 1)
}

/// A yearly transition in SYSTEMTIME form (wYear is always 0 on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionRule {
    /// 1..=12
    pub month: u8,
    /// 1..=4 = nth weekday of the month, 5 = last.
    pub week: u8,
    /// 0 = Sunday .. 6 = Saturday.
    pub day_of_week: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub millisecond: u16,
}

impl TransitionRule {
    /// Build from a POSIX style rule; `secs` is the wall clock time of day, which may be
    /// 24:00 or outside 0..86400 (TZ v3 allows -167h..167h).
    ///
    /// 24:00 becomes 23:59:59.999 of the same day, which is how Windows writes
    /// "midnight at the end of Saturday" (for example Pacific SA). A time before 00:00
    /// moves the weekday back, which is exact only for "last" rules (week 5); every other
    /// overflow (and a negative time with week 1..4, e.g. Greenland style `M3.2.0/-1`)
    /// cannot be written as one SYSTEMTIME rule and gives `None`, so callers fall back
    /// to the transition table of the current year.
    fn from_posix(month: u8, week: u8, dow: u8, secs: i32) -> Option<Self> {
        let mk = |dow: i32, h: i32, m: i32, s: i32, ms: u16| {
            Some(Self {
                month,
                week,
                day_of_week: u8::try_from(dow).ok()?,
                hour: u8::try_from(h).ok()?,
                minute: u8::try_from(m).ok()?,
                second: u8::try_from(s).ok()?,
                millisecond: ms,
            })
        };
        let dow = i32::from(dow);
        if secs == 86_400 {
            return mk(dow, 23, 59, 59, 999);
        }
        let shift = secs.div_euclid(86_400);
        if shift != 0 && !(shift < 0 && week == 5) {
            return None;
        }
        let dow = (dow + shift).rem_euclid(7);
        let secs = secs.rem_euclid(86_400);
        mk(dow, secs / 3600, secs % 3600 / 60, secs % 60, 0)
    }

    fn to_system_time(self) -> Option<SystemTime> {
        let month = match self.month {
            1 => Month::January,
            2 => Month::February,
            3 => Month::March,
            4 => Month::April,
            5 => Month::May,
            6 => Month::June,
            7 => Month::July,
            8 => Month::August,
            9 => Month::September,
            10 => Month::October,
            11 => Month::November,
            12 => Month::December,
            _ => return None,
        };
        let day_of_week = match self.day_of_week {
            0 => DayOfWeek::Sunday,
            1 => DayOfWeek::Monday,
            2 => DayOfWeek::Tuesday,
            3 => DayOfWeek::Wednesday,
            4 => DayOfWeek::Thursday,
            5 => DayOfWeek::Friday,
            6 => DayOfWeek::Saturday,
            _ => return None,
        };
        let day = match self.week {
            1 => DayOfWeekOccurrence::First,
            2 => DayOfWeekOccurrence::Second,
            3 => DayOfWeekOccurrence::Third,
            4 => DayOfWeekOccurrence::Fourth,
            5 => DayOfWeekOccurrence::Last,
            _ => return None,
        };
        Some(SystemTime {
            month,
            day_of_week,
            day,
            hour: u16::from(self.hour),
            minute: u16::from(self.minute),
            second: u16::from(self.second),
            milliseconds: self.millisecond,
        })
    }
}

/// Offsets and yearly DST rules of a zone for one year.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneRules {
    /// Standard (non-DST) offset, seconds east of UTC.
    pub std_offset: i32,
    pub dst: Option<DstRules>,
}

impl ZoneRules {
    /// Negative DST (main-format tzdata: Europe/Dublin footer
    /// `IST-1GMT0,M10.5.0,M3.5.0/1`, Africa/Casablanca +01 -> +00): Windows has no
    /// negative save, so the entry with the smaller offset becomes the standard time and
    /// the roles of the two rules swap (start <-> end, times unchanged: the start of
    /// the Windows "daylight" period is the end of the tzdata one). Dublin then becomes
    /// GMT Standard Time: bias 0, daylight bias -60, StandardDate last Sunday October
    /// 02:00, DaylightDate last Sunday March 01:00. Windows tracks Morocco through
    /// dynamic DST data, so for it only the current-year rule matters.
    fn normalized(self) -> Self {
        match self.dst {
            Some(d) if d.dst_offset < self.std_offset => Self {
                std_offset: d.dst_offset,
                dst: Some(DstRules {
                    dst_offset: self.std_offset,
                    start: d.end,
                    end: d.start,
                }),
            },
            _ => self,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DstRules {
    /// DST offset, seconds east of UTC.
    pub dst_offset: i32,
    /// Start of DST, in local standard time.
    pub start: TransitionRule,
    /// End of DST, in local daylight time.
    pub end: TransitionRule,
}

/// Everything needed for TS_TIME_ZONE_INFORMATION.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsTimeZone {
    /// Minutes, UTC = local + bias (standard bias of the zone).
    pub bias: i32,
    pub standard_name: String,
    pub daylight_name: String,
    /// When DST ends (local daylight time); `None` for zones without DST.
    pub standard_date: Option<TransitionRule>,
    pub standard_bias: i32,
    /// When DST starts (local standard time); `None` for zones without DST.
    pub daylight_date: Option<TransitionRule>,
    pub daylight_bias: i32,
}

impl WindowsTimeZone {
    /// Combine a Windows zone id with computed rules.
    pub fn from_rules(windows_id: &str, rules: &ZoneRules) -> Self {
        let name = |s: &str| truncate_utf16(s, NAME_MAX_UNITS);
        Self {
            bias: -(rules.std_offset / 60),
            standard_name: name(windows_id),
            daylight_name: name(&daylight_name(windows_id)),
            standard_date: rules.dst.map(|d| d.end),
            standard_bias: 0,
            daylight_date: rules.dst.map(|d| d.start),
            daylight_bias: rules
                .dst
                .map_or(0, |d| -((d.dst_offset - rules.std_offset) / 60)),
        }
    }

    pub fn to_timezone_info(&self) -> TimezoneInfo {
        let date =
            |r: &Option<TransitionRule>| OptionalSystemTime(r.and_then(|r| r.to_system_time()));
        TimezoneInfo {
            bias: self.bias,
            standard_name: self.standard_name.clone(),
            standard_date: date(&self.standard_date),
            standard_bias: self.standard_bias,
            daylight_name: self.daylight_name.clone(),
            daylight_date: date(&self.daylight_date),
            daylight_bias: self.daylight_bias,
        }
    }
}

fn truncate_utf16(s: &str, max: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= max
        })
        .collect()
}

// ---------------------------------------------------------------------------------
// Calendar helpers (proleptic Gregorian, days since 1970-01-01).

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    days_from_civil(
        if m == 12 { y + 1 } else { y },
        if m == 12 { 1 } else { m + 1 },
        1,
    ) - days_from_civil(y, m, 1)
}

/// Year of a unix timestamp (UTC).
fn year_of(unix: i64) -> i64 {
    civil_from_days(unix.div_euclid(86_400)).0
}

// ---------------------------------------------------------------------------------
// TZif

/// The parts of a TZif file we use (the 64-bit block of v2+, else the v1 block).
#[derive(Debug, Default)]
pub struct Tzif {
    /// (utoff seconds, is_dst)
    types: Vec<(i32, bool)>,
    /// (unix time of transition, index into `types`)
    transitions: Vec<(i64, usize)>,
    /// POSIX TZ string of the footer (v2+), without the newlines.
    footer: String,
}

fn be_u32(b: &[u8], at: usize) -> Option<usize> {
    let v = u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?);
    usize::try_from(v).ok()
}

impl Tzif {
    /// Parse a TZif file (RFC 9636). Returns `None` for malformed data.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let (counts, mut pos) = Self::header(data, 0)?;
        let version = *data.get(4)?;
        if version >= b'2' {
            // skip the v1 block, then read the second header with 8-byte times
            pos += Self::block_len(counts, 4);
            let (c2, p2) = Self::header(data, pos)?;
            return Self::body(data, c2, p2, 8, true);
        }
        Self::body(data, counts, pos, 4, false)
    }

    /// (isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt), offset after header.
    fn header(data: &[u8], at: usize) -> Option<([usize; 6], usize)> {
        if data.get(at..at + 4)? != b"TZif" {
            return None;
        }
        let mut c = [0usize; 6];
        for (i, slot) in c.iter_mut().enumerate() {
            *slot = be_u32(data, at + 20 + 4 * i)?;
        }
        Some((c, at + 44))
    }

    fn block_len(c: [usize; 6], tsize: usize) -> usize {
        let [isut, isstd, leap, time, typ, chars] = c;
        time * tsize + time + typ * 6 + chars + leap * (tsize + 4) + isstd + isut
    }

    fn body(data: &[u8], c: [usize; 6], pos: usize, tsize: usize, v2: bool) -> Option<Self> {
        let [_, _, _, timecnt, typecnt, _] = c;
        if typecnt == 0 {
            return None;
        }
        let times_at = pos;
        let idx_at = times_at + timecnt * tsize;
        let types_at = idx_at + timecnt;
        let mut transitions = Vec::with_capacity(timecnt);
        for i in 0..timecnt {
            let t = if tsize == 8 {
                i64::from_be_bytes(
                    data.get(times_at + 8 * i..times_at + 8 * i + 8)?
                        .try_into()
                        .ok()?,
                )
            } else {
                i64::from(i32::from_be_bytes(
                    data.get(times_at + 4 * i..times_at + 4 * i + 4)?
                        .try_into()
                        .ok()?,
                ))
            };
            let idx = usize::from(*data.get(idx_at + i)?);
            transitions.push((t, idx));
        }
        let mut types = Vec::with_capacity(typecnt);
        for i in 0..typecnt {
            let at = types_at + 6 * i;
            let off = i32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?);
            types.push((off, *data.get(at + 4)? != 0));
        }
        if transitions.iter().any(|&(_, i)| i >= typecnt) {
            return None;
        }
        let mut footer = String::new();
        if v2 {
            let end = pos + Self::block_len(c, tsize);
            let rest = data.get(end..)?;
            if rest.first() == Some(&b'\n') {
                let rest = &rest[1..];
                let n = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
                footer = String::from_utf8_lossy(&rest[..n]).into_owned();
            }
        }
        Some(Self {
            types,
            transitions,
            footer,
        })
    }

    /// Offset and DST rules for `year`: the footer rule when it has `Mm.w.d` rules, else
    /// derived from the transition table, else a fixed offset.
    pub fn rules_for_year(&self, year: i64) -> ZoneRules {
        if let Some(p) = parse_posix_tz(&self.footer) {
            // A footer without DST is trusted only when the table has none in `year`
            // (Morocco lists its yearly Ramadan shifts in the table, not in the footer).
            if p.dst.is_some() || self.table_dst_in_year(year).is_none() {
                return p.rules();
            }
        }
        self.rules_from_table(year)
    }

    fn table_dst_in_year(&self, year: i64) -> Option<ZoneRules> {
        let r = self.rules_from_table(year);
        r.dst.map(|_| r)
    }

    /// Derive rules from the transitions inside `year` (works for zones whose footer is
    /// missing or uses Julian-day rules, as long as the file lists that year).
    pub fn rules_from_table(&self, year: i64) -> ZoneRules {
        let lo = days_from_civil(year, 1, 1) * 86_400;
        let hi = days_from_civil(year + 1, 1, 1) * 86_400;
        let mut start = None;
        let mut end = None;
        let (mut std_off, mut dst_off) = (None, None);
        for (i, &(t, idx)) in self.transitions.iter().enumerate() {
            if t < lo || t >= hi {
                continue;
            }
            let (new_off, new_dst) = self.types[idx];
            let (prev_off, prev_dst) = if i == 0 {
                self.types[0]
            } else {
                self.types[self.transitions[i - 1].1]
            };
            let local = t + i64::from(prev_off);
            let Some(rule) = Self::rule_of_local(local) else {
                continue;
            };
            if new_dst && !prev_dst {
                start = Some(rule);
                std_off = Some(prev_off);
                dst_off = Some(new_off);
            } else if !new_dst && prev_dst {
                end = Some(rule);
                std_off = Some(new_off);
                dst_off = dst_off.or(Some(prev_off));
            }
        }
        if let (Some(start), Some(end), Some(std_offset), Some(dst_offset)) =
            (start, end, std_off, dst_off)
        {
            return ZoneRules {
                std_offset,
                dst: Some(DstRules {
                    dst_offset,
                    start,
                    end,
                }),
            }
            .normalized();
        }
        // No (complete) DST pair: fixed offset in effect at the end of the year.
        let last = self
            .transitions
            .iter()
            .take_while(|&&(t, _)| t < hi)
            .last()
            .map_or(self.types[0], |&(_, i)| self.types[i]);
        ZoneRules {
            std_offset: last.0,
            dst: None,
        }
    }

    /// SYSTEMTIME rule for a local wall clock time (seconds since the epoch, local).
    ///
    /// A transition at exactly 00:00 becomes 23:59:59.999 of the previous day, the same
    /// form the footer path gives for `/24` rules (Santiago: first Saturday 24:00).
    fn rule_of_local(local: i64) -> Option<TransitionRule> {
        let mut days = local.div_euclid(86_400);
        let mut secs = i32::try_from(local.rem_euclid(86_400)).ok()?;
        if secs == 0 {
            days -= 1;
            secs = 86_400;
        }
        let (y, m, d) = civil_from_days(days);
        let dow = u8::try_from((days + 4).rem_euclid(7)).unwrap_or(0);
        let week = if d + 7 > days_in_month(y, m) {
            5
        } else {
            (d - 1) / 7 + 1
        };
        TransitionRule::from_posix(u8::try_from(m).ok()?, u8::try_from(week).ok()?, dow, secs)
    }
}

// ---------------------------------------------------------------------------------
// POSIX TZ string (footer), e.g. `CET-1CEST,M3.5.0,M10.5.0/3`

#[derive(Debug, PartialEq, Eq)]
struct PosixTz {
    std_offset: i32,
    dst: Option<PosixDst>,
}

impl PosixTz {
    fn rules(&self) -> ZoneRules {
        ZoneRules {
            std_offset: self.std_offset,
            dst: self.dst.as_ref().map(|d| DstRules {
                dst_offset: d.offset,
                start: d.start,
                end: d.end,
            }),
        }
        .normalized()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PosixDst {
    offset: i32,
    start: TransitionRule,
    end: TransitionRule,
}

struct Cur<'a>(&'a [u8]);

impl Cur<'_> {
    fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }
    fn bump(&mut self) {
        self.0 = &self.0[1.min(self.0.len())..];
    }
    fn name(&mut self) -> Option<()> {
        if self.peek()? == b'<' {
            let n = self.0.iter().position(|&b| b == b'>')?;
            self.0 = &self.0[n + 1..];
        } else {
            let n = self
                .0
                .iter()
                .take_while(|b| b.is_ascii_alphabetic())
                .count();
            if n < 3 {
                return None;
            }
            self.0 = &self.0[n..];
        }
        Some(())
    }
    fn num(&mut self) -> Option<i32> {
        let n = self.0.iter().take_while(|b| b.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        let v = std::str::from_utf8(&self.0[..n]).ok()?.parse().ok()?;
        self.0 = &self.0[n..];
        Some(v)
    }
    /// `[+-]hh[:mm[:ss]]` in seconds, sign as written. Checked: hh up to 167 (TZ v3),
    /// mm and ss up to 59; anything else is rejected.
    fn hms(&mut self) -> Option<i32> {
        let sign = match self.peek()? {
            b'-' => {
                self.bump();
                -1
            }
            b'+' => {
                self.bump();
                1
            }
            _ => 1,
        };
        let h = self.num()?;
        if h > 167 {
            return None;
        }
        let mut secs = h * 3600;
        if self.peek() == Some(b':') {
            self.bump();
            let m = self.num()?;
            if m > 59 {
                return None;
            }
            secs += m * 60;
            if self.peek() == Some(b':') {
                self.bump();
                let sec = self.num()?;
                if sec > 59 {
                    return None;
                }
                secs += sec;
            }
        }
        Some(sign * secs)
    }
    /// `Mm.w.d[/time]`; Julian forms are not representable as SYSTEMTIME rules.
    fn rule(&mut self) -> Option<TransitionRule> {
        if self.peek()? != b'M' {
            return None;
        }
        self.bump();
        let m = self.num()?;
        (self.peek()? == b'.').then(|| self.bump())?;
        let w = self.num()?;
        (self.peek()? == b'.').then(|| self.bump())?;
        let d = self.num()?;
        let secs = if self.peek() == Some(b'/') {
            self.bump();
            self.hms()?
        } else {
            7200
        };
        if !(1..=12).contains(&m) || !(1..=5).contains(&w) || !(0..=6).contains(&d) {
            return None;
        }
        TransitionRule::from_posix(
            u8::try_from(m).ok()?,
            u8::try_from(w).ok()?,
            u8::try_from(d).ok()?,
            secs,
        )
    }
}

/// Parse a POSIX TZ string; `None` when empty or when it uses rules we cannot express.
fn parse_posix_tz(s: &str) -> Option<PosixTz> {
    let mut c = Cur(s.as_bytes());
    c.name()?;
    // POSIX offsets are positive west of Greenwich.
    let std_offset = -c.hms()?;
    if c.peek().is_none() {
        return Some(PosixTz {
            std_offset,
            dst: None,
        });
    }
    c.name()?;
    let offset = if matches!(c.peek(), Some(b',') | None) {
        std_offset + 3600
    } else {
        -c.hms()?
    };
    (c.peek()? == b',').then(|| c.bump())?;
    let start = c.rule()?;
    (c.peek()? == b',').then(|| c.bump())?;
    let end = c.rule()?;
    if c.peek().is_some() {
        return None;
    }
    Some(PosixTz {
        std_offset,
        dst: Some(PosixDst { offset, start, end }),
    })
}

// ---------------------------------------------------------------------------------
// System lookup

fn zoneinfo_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(d) = std::env::var_os("TZDIR").filter(|d| !d.is_empty()) {
        v.push(PathBuf::from(d));
    }
    for d in [
        "/usr/share/zoneinfo",
        "/usr/lib/zoneinfo",
        "/usr/share/lib/zoneinfo",
        "/etc/zoneinfo",
    ] {
        v.push(PathBuf::from(d));
    }
    v
}

/// Representative zones, in preference order, used to pick a Windows zone id for a TZif
/// file or TZ string whose name has no CLDR mapping (`CET`, `EST5EDT`, `HST`, ...): the
/// first zone whose computed offset and DST rules are identical wins (so `CET` becomes
/// W. Europe and `EET` FLE, not Romance or GTB).
const PREFERRED_ZONES: &[&str] = &[
    "Pacific/Honolulu",
    "America/Anchorage",
    "America/Los_Angeles",
    "America/Phoenix",
    "America/Denver",
    "America/Chicago",
    "America/New_York",
    "America/Bogota",
    "America/Halifax",
    "America/Sao_Paulo",
    "Etc/UTC",
    "Europe/London",
    "Europe/Berlin",
    "Europe/Helsinki",
    "Africa/Johannesburg",
    "Europe/Moscow",
    "Asia/Dubai",
    "Asia/Kolkata",
    "Asia/Shanghai",
    "Asia/Tokyo",
    "Australia/Sydney",
    "Pacific/Auckland",
];

/// First preferred zone below `dir` whose rules for `year` equal `rules`.
fn guess_windows_id(rules: &ZoneRules, dir: &Path, year: i64) -> Option<&'static str> {
    PREFERRED_ZONES.iter().find_map(|rep| {
        let id = windows_zone_id(rep)?;
        let tzif = Tzif::parse(&std::fs::read(dir.join(rep)).ok()?)?;
        (tzif.rules_for_year(year) == *rules).then_some(id)
    })
}

/// Compute the Windows time zone data for IANA zone `iana` at unix time `now`, reading
/// the TZif file below `zoneinfo_dir`. A name without Windows mapping but with a TZif
/// file (`CET`, `EST5EDT`) keeps its computed rules and gets the id of the first
/// preferred zone with the same offset and DST shape. `None` when the file is missing
/// or malformed or nothing matches.
pub fn resolve_in(iana: &str, zoneinfo_dir: &Path, now: i64) -> Option<WindowsTimeZone> {
    if iana.starts_with('/') || iana.split('/').any(|p| p == "..") {
        return None;
    }
    let data = std::fs::read(zoneinfo_dir.join(iana)).ok()?;
    let year = year_of(now);
    let rules = Tzif::parse(&data)?.rules_for_year(year);
    let id = match windows_zone_id(iana) {
        Some(id) => id,
        None => guess_windows_id(&rules, zoneinfo_dir, year)?,
    };
    Some(WindowsTimeZone::from_rules(id, &rules))
}

fn resolve(iana: &str, now: i64) -> Option<WindowsTimeZone> {
    zoneinfo_dirs()
        .iter()
        .find_map(|d| resolve_in(iana, d, now))
}

/// `TZ` given as a POSIX string (`CET-1CEST,M3.5.0,M10.5.0/3`): rules come from the
/// footer parser, the Windows id from the preferred zones with the same rules.
pub fn resolve_posix_in(tz: &str, zoneinfo_dir: &Path, now: i64) -> Option<WindowsTimeZone> {
    let rules = parse_posix_tz(tz)?.rules();
    let id = guess_windows_id(&rules, zoneinfo_dir, year_of(now))?;
    Some(WindowsTimeZone::from_rules(id, &rules))
}

/// Same for the bytes of a TZif file whose name is unknown.
pub fn resolve_bytes_in(data: &[u8], zoneinfo_dir: &Path, now: i64) -> Option<WindowsTimeZone> {
    let year = year_of(now);
    let rules = Tzif::parse(data)?.rules_for_year(year);
    let id = guess_windows_id(&rules, zoneinfo_dir, year)?;
    Some(WindowsTimeZone::from_rules(id, &rules))
}

/// Zone names listed in `zone1970.tab` / `zone.tab` (canonical names, no aliases).
fn canonical_names(dir: &Path) -> Vec<String> {
    ["zone1970.tab", "zone.tab"]
        .iter()
        .find_map(|f| std::fs::read_to_string(dir.join(f)).ok())
        .map(|t| {
            t.lines()
                .filter(|l| !l.starts_with('#'))
                .filter_map(|l| l.split('\t').nth(2))
                .map(|n| n.trim().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Identify the zone of a TZif file copied to `/etc/localtime` by comparing its bytes
/// with the files of the mapped zones below `dir` (size first, then content). The first
/// match that is a canonical name (listed in `zone1970.tab`) wins, otherwise the first
/// match in table order.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn identify_in(data: &[u8], dir: &Path) -> Option<String> {
    let canonical = canonical_names(dir);
    let mut first = None;
    for &(name, _) in windows_zones::IANA_TO_WINDOWS {
        let path = dir.join(name);
        let same_len = std::fs::metadata(&path)
            .is_ok_and(|m| usize::try_from(m.len()).is_ok_and(|l| l == data.len()));
        if !same_len || std::fs::read(&path).ok().as_deref() != Some(data) {
            continue;
        }
        if canonical.iter().any(|c| c == name) {
            return Some(name.to_owned());
        }
        first.get_or_insert(name);
    }
    first.map(str::to_owned)
}

/// Normalise a `TZ` value: leading `:` and a zoneinfo path prefix are removed.
fn normalise_tz(tz: &str) -> Option<String> {
    let t = tz.trim().trim_start_matches(':');
    let t = t
        .find("zoneinfo/")
        .map_or(t, |i| &t[i + "zoneinfo/".len()..]);
    (!t.is_empty()).then(|| t.to_owned())
}

/// The explicit setting: `RDSPAN_TIMEZONE`, else `TZ` (raw value).
fn explicit_tz() -> Option<String> {
    std::env::var("RDSPAN_TIMEZONE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("TZ").ok())
}

/// IANA name of the local zone: `RDSPAN_TIMEZONE`, else `TZ`, else the `/etc/localtime`
/// symlink target (any `.../zoneinfo/<name>` layout), else - when `/etc/localtime` is a
/// regular file - the zone whose file has identical bytes, else `/etc/timezone`.
pub fn local_iana_name() -> Option<String> {
    if let Some(raw) = explicit_tz() {
        return normalise_tz(&raw);
    }
    #[cfg(unix)]
    {
        let lt = Path::new("/etc/localtime");
        if let Some(n) = std::fs::read_link(lt)
            .ok()
            .and_then(|p| normalise_tz(&p.to_string_lossy()))
        {
            return Some(n);
        }
        if let Some(n) = std::fs::read(lt)
            .ok()
            .and_then(|data| zoneinfo_dirs().iter().find_map(|d| identify_in(&data, d)))
        {
            return Some(n);
        }
        if let Ok(s) = std::fs::read_to_string("/etc/timezone") {
            return s.lines().next().and_then(normalise_tz);
        }
    }
    None
}

/// Windows time zone data for the local zone (or `RDSPAN_TIMEZONE`), `None` when it
/// cannot be resolved (caller falls back to a bias-only description).
pub fn local_windows_timezone() -> Option<WindowsTimeZone> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())?;
    if let Some(raw) = explicit_tz() {
        let name = normalise_tz(&raw)?;
        return resolve(&name, now).or_else(|| {
            let posix = raw.trim().trim_start_matches(':');
            zoneinfo_dirs()
                .iter()
                .find_map(|d| resolve_posix_in(posix, d, now))
        });
    }
    if let Some(z) = local_iana_name().and_then(|n| resolve(&n, now)) {
        return Some(z);
    }
    // Unknown name: use the offsets and rules of /etc/localtime itself.
    let data = std::fs::read("/etc/localtime").ok()?;
    zoneinfo_dirs()
        .iter()
        .find_map(|d| resolve_bytes_in(&data, d, now))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUCHAREST: &[u8] = include_bytes!("../tests/data/tz/Bucharest");
    const BERLIN: &[u8] = include_bytes!("../tests/data/tz/Berlin");
    const NEW_YORK: &[u8] = include_bytes!("../tests/data/tz/New_York");
    const SYDNEY: &[u8] = include_bytes!("../tests/data/tz/Sydney");
    const KOLKATA: &[u8] = include_bytes!("../tests/data/tz/Kolkata");
    const SANTIAGO: &[u8] = include_bytes!("../tests/data/tz/Santiago");

    fn tz(id: &str, data: &[u8]) -> WindowsTimeZone {
        let t = Tzif::parse(data).expect("tzif");
        WindowsTimeZone::from_rules(id, &t.rules_for_year(2026))
    }

    fn r(month: u8, week: u8, dow: u8, hour: u8) -> Option<TransitionRule> {
        Some(TransitionRule {
            month,
            week,
            day_of_week: dow,
            hour,
            minute: 0,
            second: 0,
            millisecond: 0,
        })
    }

    #[test]
    fn w_europe_berlin() {
        // Windows registry TZI of "W. Europe Standard Time": Bias -60, DaylightBias -60,
        // StandardStart last Sunday October 03:00, DaylightStart last Sunday March 02:00.
        let z = tz("W. Europe Standard Time", BERLIN);
        assert_eq!(z.bias, -60);
        assert_eq!(z.daylight_bias, -60);
        assert_eq!(z.standard_bias, 0);
        assert_eq!(z.standard_date, r(10, 5, 0, 3));
        assert_eq!(z.daylight_date, r(3, 5, 0, 2));
        assert_eq!(z.daylight_name, "W. Europe Daylight Time");
    }

    #[test]
    fn gtb_bucharest() {
        // GTB Standard Time: Bias -120; Oct last Sunday 04:00; March last Sunday 03:00.
        let z = tz("GTB Standard Time", BUCHAREST);
        assert_eq!(z.bias, -120);
        assert_eq!(z.daylight_bias, -60);
        assert_eq!(z.standard_date, r(10, 5, 0, 4));
        assert_eq!(z.daylight_date, r(3, 5, 0, 3));
    }

    #[test]
    fn eastern_new_york() {
        let z = tz("Eastern Standard Time", NEW_YORK);
        assert_eq!(z.bias, 300);
        assert_eq!(z.daylight_bias, -60);
        assert_eq!(z.standard_date, r(11, 1, 0, 2));
        assert_eq!(z.daylight_date, r(3, 2, 0, 2));
    }

    #[test]
    fn aus_eastern_sydney_southern_hemisphere() {
        let z = tz("AUS Eastern Standard Time", SYDNEY);
        assert_eq!(z.bias, -600);
        assert_eq!(z.daylight_bias, -60);
        assert_eq!(z.standard_date, r(4, 1, 0, 3));
        assert_eq!(z.daylight_date, r(10, 1, 0, 2));
    }

    #[test]
    fn india_no_dst() {
        let z = tz("India Standard Time", KOLKATA);
        assert_eq!(z.bias, -330);
        assert_eq!((z.standard_date, z.daylight_date), (None, None));
        assert_eq!((z.standard_bias, z.daylight_bias), (0, 0));
        let ti = z.to_timezone_info();
        assert_eq!(ti.standard_date, OptionalSystemTime(None));
    }

    #[test]
    fn pacific_sa_santiago_midnight_rules() {
        // Pacific SA: Bias 240; Sat 24:00 transitions are written 23:59:59.999 by Windows.
        let z = tz("Pacific SA Standard Time", SANTIAGO);
        assert_eq!(z.bias, 240);
        assert_eq!(z.daylight_bias, -60);
        let late = |m| TransitionRule {
            month: m,
            week: 1,
            day_of_week: 6,
            hour: 23,
            minute: 59,
            second: 59,
            millisecond: 999,
        };
        assert_eq!(z.standard_date, Some(late(4)));
        assert_eq!(z.daylight_date, Some(late(9)));
    }

    #[test]
    fn table_derivation_matches_footer() {
        // The fixtures are "fat" files listing 2026, so both paths can be compared.
        for data in [BERLIN, BUCHAREST, NEW_YORK, SYDNEY, KOLKATA] {
            let t = Tzif::parse(data).unwrap();
            assert!(!t.footer.is_empty());
            assert_eq!(t.rules_for_year(2026), t.rules_from_table(2026));
        }
    }

    #[test]
    fn posix_footer_parsing() {
        let p = parse_posix_tz("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        assert_eq!(p.std_offset, 3600);
        let d = p.dst.unwrap();
        assert_eq!(d.offset, 7200);
        assert_eq!(d.start, r(3, 5, 0, 2).unwrap());
        assert_eq!(d.end, r(10, 5, 0, 3).unwrap());
        assert_eq!(parse_posix_tz("<+0530>-5:30").unwrap().std_offset, 19800);
        assert_eq!(
            parse_posix_tz("EST5EDT,M3.2.0,M11.1.0").unwrap().std_offset,
            -18000
        );
        // negative rule time (Greenland): Sunday -1h = Saturday 23:00
        let g = parse_posix_tz("<-02>2<-01>,M3.5.0/-1,M10.5.0/0")
            .unwrap()
            .dst
            .unwrap();
        assert_eq!(g.start, r(3, 5, 6, 23).unwrap());
        assert!(parse_posix_tz("").is_none());
        assert!(parse_posix_tz("EST5EDT,J60,J300").is_none());
    }

    #[test]
    fn bad_tzif_is_rejected() {
        assert!(Tzif::parse(b"").is_none());
        assert!(Tzif::parse(b"TZif2").is_none());
        assert!(Tzif::parse(&BERLIN[..100]).is_none());
    }

    #[test]
    fn calendar_helpers() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2026, 3, 29)), (2026, 3, 29));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(year_of(1_798_761_600), 2027); // 2027-01-01T00:00:00Z
    }

    #[test]
    fn table_is_sorted_and_maps_common_zones() {
        let t = windows_zones::IANA_TO_WINDOWS;
        assert!(t.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(table_len() > 500);
        for (iana, win) in [
            ("Europe/Berlin", "W. Europe Standard Time"),
            ("Europe/Paris", "Romance Standard Time"),
            ("Europe/Bucharest", "GTB Standard Time"),
            ("Europe/London", "GMT Standard Time"),
            ("Europe/Moscow", "Russian Standard Time"),
            ("America/New_York", "Eastern Standard Time"),
            ("America/Chicago", "Central Standard Time"),
            ("America/Los_Angeles", "Pacific Standard Time"),
            ("Asia/Tokyo", "Tokyo Standard Time"),
            ("Asia/Kolkata", "India Standard Time"),
            ("Asia/Shanghai", "China Standard Time"),
            ("Australia/Sydney", "AUS Eastern Standard Time"),
            ("America/Sao_Paulo", "E. South America Standard Time"),
            ("UTC", "UTC"),
            ("Etc/UTC", "UTC"),
        ] {
            assert_eq!(windows_zone_id(iana), Some(win), "{iana}");
        }
        // link aliases follow their target
        assert_eq!(
            windows_zone_id("Europe/Kiev"),
            windows_zone_id("Europe/Kyiv")
        );
        assert_eq!(
            windows_zone_id("Asia/Calcutta"),
            Some("India Standard Time")
        );
        assert_eq!(windows_zone_id("Mars/Olympus"), None);
    }

    #[test]
    fn names() {
        assert_eq!(
            daylight_name("Romance Standard Time"),
            "Romance Daylight Time"
        );
        assert_eq!(daylight_name("UTC"), "UTC");
        let z = WindowsTimeZone::from_rules(
            &"X".repeat(40),
            &ZoneRules {
                std_offset: 0,
                dst: None,
            },
        );
        assert_eq!(z.standard_name.len(), 31);
    }

    #[test]
    fn resolve_in_reads_files_and_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!("rdspan-tz-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Europe")).unwrap();
        std::fs::write(dir.join("Europe/Berlin"), BERLIN).unwrap();
        let z = resolve_in("Europe/Berlin", &dir, 1_780_000_000).unwrap();
        assert_eq!(z.standard_name, "W. Europe Standard Time");
        assert_eq!(z.bias, -60);
        assert!(resolve_in("Europe/Paris", &dir, 0).is_none()); // no file
        assert!(resolve_in("../Europe/Berlin", &dir, 0).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timezone_info_encoding_fields() {
        let ti = tz("W. Europe Standard Time", BERLIN).to_timezone_info();
        assert_eq!(ti.bias, -60);
        let sd = ti.standard_date.0.unwrap();
        assert_eq!(
            (sd.month, sd.day_of_week, sd.day, sd.hour),
            (
                Month::October,
                DayOfWeek::Sunday,
                DayOfWeekOccurrence::Last,
                3
            )
        );
        assert_eq!(ti.daylight_bias, -60);
    }

    fn tzif_of(types: &[(i32, bool)], transitions: &[(i64, usize)], footer: &str) -> Tzif {
        Tzif {
            types: types.to_vec(),
            transitions: transitions.to_vec(),
            footer: footer.to_owned(),
        }
    }

    fn utc(y: i64, m: i64, d: i64, h: i64) -> i64 {
        days_from_civil(y, m, d) * 86_400 + h * 3600
    }

    #[test]
    fn negative_dst_dublin_footer_becomes_gmt_standard() {
        let t = tzif_of(&[(0, false)], &[], "IST-1GMT0,M10.5.0,M3.5.0/1");
        let z = WindowsTimeZone::from_rules("GMT Standard Time", &t.rules_for_year(2026));
        assert_eq!(z.bias, 0);
        assert_eq!(z.daylight_bias, -60);
        assert_eq!(z.standard_date, r(10, 5, 0, 2));
        assert_eq!(z.daylight_date, r(3, 5, 0, 1));
    }

    #[test]
    fn negative_dst_table_path_casablanca_style() {
        // +01 standard, +00 flagged DST during Ramadan (2026-02-15 .. 2026-03-22).
        let t = tzif_of(
            &[(3600, false), (0, true)],
            &[(utc(2026, 2, 15, 1), 1), (utc(2026, 3, 22, 2), 0)],
            "<+01>-1",
        );
        let z = WindowsTimeZone::from_rules("Morocco Standard Time", &t.rules_for_year(2026));
        assert_eq!(z.bias, 0);
        assert_eq!(z.daylight_bias, -60);
        assert_eq!(z.daylight_date, r(3, 4, 0, 2)); // +01 resumes: old "end" rule
        assert_eq!(z.standard_date, r(2, 3, 0, 2));
    }

    #[test]
    fn posix_parser_rejects_overflow_without_panicking() {
        assert!(parse_posix_tz("EST5EDT,M3.2.0/9999999,M11.1.0").is_none());
        assert!(parse_posix_tz("EST5EDT,M3.2.0/168,M11.1.0").is_none());
        assert!(parse_posix_tz("EST99999999999999999999").is_none());
        assert!(parse_posix_tz("EST5:60").is_none());
        assert!(parse_posix_tz("EST5EDT,M3.2.0/167:59:59,M11.1.0").is_none()); // week 2 + overflow
        assert!(parse_posix_tz("EST5EDT,M3.5.0/-167,M11.1.0").is_some());
    }

    #[test]
    fn negative_rule_time_with_week_1_to_4_uses_table() {
        assert!(parse_posix_tz("<-02>2<-01>,M3.2.0/-1,M10.5.0/0").is_none());
        // such a footer falls back to the transition table
        let t = tzif_of(
            &[(-7200, false), (-3600, true)],
            &[(utc(2026, 3, 8, 3), 1), (utc(2026, 10, 25, 2), 0)],
            "<-02>2<-01>,M3.2.0/-1,M10.5.0/0",
        );
        let rules = t.rules_for_year(2026);
        let d = rules.dst.unwrap();
        assert_eq!(rules.std_offset, -7200);
        assert_eq!(d.start, r(3, 2, 0, 1).unwrap()); // Sun Mar 8 01:00 local standard
    }

    #[test]
    fn table_path_midnight_transitions_match_footer_form() {
        // Santiago shaped, no footer: DST starts Sun 00:00 local standard (-04),
        // ends Sun 00:00 local daylight (-03), i.e. Saturday 24:00 in POSIX terms.
        let sat = |m| {
            Some(TransitionRule {
                month: m,
                week: 1,
                day_of_week: 6,
                hour: 23,
                minute: 59,
                second: 59,
                millisecond: 999,
            })
        };
        let full = tzif_of(
            &[(-14_400, false), (-10_800, true)],
            &[
                (utc(2026, 1, 1, 0), 1),
                (utc(2026, 4, 5, 3), 0),
                (utc(2026, 9, 6, 4), 1),
            ],
            "",
        );
        let z = WindowsTimeZone::from_rules("Pacific SA Standard Time", &full.rules_for_year(2026));
        assert_eq!(z.standard_date, sat(4));
        assert_eq!(z.daylight_date, sat(9));
        assert_eq!(z.daylight_bias, -60);
    }

    fn temp_zoneinfo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rdspan-tz-{tag}-{}", std::process::id()));
        for (name, data) in [
            ("Europe/Berlin", BERLIN),
            ("Europe/Helsinki", BUCHAREST),
            ("America/New_York", NEW_YORK),
            ("CET", BERLIN),
            ("EST5EDT", NEW_YORK),
        ] {
            let p = dir.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        dir
    }

    #[test]
    fn unmapped_names_and_posix_strings_match_preferred_zones() {
        let dir = temp_zoneinfo("guess");
        let now = utc(2026, 6, 1, 0);
        let cet = resolve_in("CET", &dir, now).unwrap();
        assert_eq!(cet.standard_name, "W. Europe Standard Time");
        assert_eq!(cet.standard_date, r(10, 5, 0, 3));
        let est = resolve_in("EST5EDT", &dir, now).unwrap();
        assert_eq!(est.standard_name, "Eastern Standard Time");
        let p = resolve_posix_in("EST5EDT,M3.2.0,M11.1.0", &dir, now).unwrap();
        assert_eq!(p, est);
        let b = resolve_bytes_in(BERLIN, &dir, now).unwrap();
        assert_eq!(b.standard_name, "W. Europe Standard Time");
        assert!(resolve_posix_in("XYZ-3", &dir, now).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regular_file_localtime_is_identified_by_content() {
        let dir = temp_zoneinfo("ident");
        std::fs::write(
            dir.join("zone1970.tab"),
            "# c\nDE\t+52+013\tEurope/Berlin\n",
        )
        .unwrap();
        assert_eq!(identify_in(BERLIN, &dir).as_deref(), Some("Europe/Berlin"));
        assert_eq!(
            identify_in(NEW_YORK, &dir).as_deref(),
            Some("America/New_York")
        );
        assert_eq!(identify_in(KOLKATA, &dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
