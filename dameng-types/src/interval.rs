//! INTERVAL values (wire types 20 YEAR TO MONTH, 21 DAY TO SECOND).
//!
//! Layout (captured on DM 8.1.2.128, go-dm q.go / r.go):
//!
//! ```text
//! INTERVAL YEAR TO MONTH — 12 bytes
//!   0  i32 LE  years
//!   4  i32 LE  months
//!   8  u8      (lead_scale << 4) | sec_scale
//!   9  u8      kind (0 YEAR, 1 YEAR TO MONTH, 2 MONTH)
//!   10 2 bytes reserved
//!
//! INTERVAL DAY TO SECOND — 24 bytes
//!   0  i32 LE  days
//!   4  i32 LE  hours
//!   8  i32 LE  minutes
//!   12 i32 LE  seconds
//!   16 i32 LE  fraction (microseconds)
//!   20 u8      (lead_scale << 4) | sec_scale
//!   21 u8      kind (see [`IntervalDsKind`])
//!   22 2 bytes reserved
//! ```
//!
//! Negative intervals carry every field negated. The text form matches
//! go-dm's `DmIntervalYM.String()` / `DmIntervalDT.String()`, which is also
//! valid DM literal syntax.

use std::fmt;

/// Field range of an INTERVAL YEAR TO MONTH value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntervalYmKind {
    /// INTERVAL YEAR
    Year,
    /// INTERVAL YEAR TO MONTH
    YearToMonth,
    /// INTERVAL MONTH
    Month,
}

/// INTERVAL YEAR TO MONTH value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntervalYm {
    pub years: i32,
    pub months: i32,
    pub kind: IntervalYmKind,
    /// Declared leading-field precision (e.g. 3 for YEAR(3)).
    pub lead_scale: u8,
}

impl IntervalYm {
    /// Parse a 12-byte wire cell.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < 10 {
            return None;
        }
        let i32at = |o: usize| i32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let kind = match b[9] {
            0 => IntervalYmKind::Year,
            1 => IntervalYmKind::YearToMonth,
            2 => IntervalYmKind::Month,
            _ => return None,
        };
        Some(Self {
            years: i32at(0),
            months: i32at(4),
            kind,
            lead_scale: (b[8] >> 4) & 0x0F,
        })
    }

    /// Total number of months (`years * 12 + months`), sign preserved.
    pub fn total_months(&self) -> i64 {
        i64::from(self.years) * 12 + i64::from(self.months)
    }
}

impl fmt::Display for IntervalYm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let negative = self.years < 0 || self.months < 0;
        let sign = if negative { "-" } else { "" };
        let lead = self.lead_scale as usize;
        let year = pad(self.years.unsigned_abs().to_string(), lead);
        let month2 = format!("{:02}", self.months.unsigned_abs());
        let tail = format!(" YEAR({lead})");
        let text = match self.kind {
            IntervalYmKind::Year => format!("'{year}'{tail}"),
            IntervalYmKind::YearToMonth => format!("'{year}-{month2}'{tail} TO MONTH"),
            IntervalYmKind::Month => {
                format!("'{}' MONTH({lead})", pad(self.months.unsigned_abs().to_string(), lead))
            }
        };
        write!(f, "INTERVAL {sign}{text}")
    }
}

/// Field range of an INTERVAL DAY TO SECOND value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IntervalDsKind {
    /// INTERVAL DAY
    Day = 3,
    /// INTERVAL DAY TO HOUR
    DayToHour = 4,
    /// INTERVAL DAY TO MINUTE
    DayToMinute = 5,
    /// INTERVAL DAY TO SECOND
    DayToSecond = 6,
    /// INTERVAL HOUR
    Hour = 7,
    /// INTERVAL HOUR TO MINUTE
    HourToMinute = 8,
    /// INTERVAL HOUR TO SECOND
    HourToSecond = 9,
    /// INTERVAL MINUTE
    Minute = 10,
    /// INTERVAL MINUTE TO SECOND
    MinuteToSecond = 11,
    /// INTERVAL SECOND
    Second = 12,
}

/// INTERVAL DAY TO SECOND value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntervalDs {
    pub days: i32,
    pub hours: i32,
    pub minutes: i32,
    pub seconds: i32,
    /// Fractional seconds in microseconds.
    pub micros: i32,
    /// Whether the interval is negative; the fields above are magnitudes.
    pub negative: bool,
    pub kind: IntervalDsKind,
    /// Declared leading-field precision (e.g. 3 for DAY(3)).
    pub lead_scale: u8,
    /// Declared fractional-second precision (e.g. 6 for SECOND(6)).
    pub sec_scale: u8,
}

impl IntervalDs {
    /// Parse a 24-byte wire cell.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < 22 {
            return None;
        }
        let i32at = |o: usize| i32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let mag = |v: i32| v.unsigned_abs() as i32;
        let kind = match b[21] {
            3 => IntervalDsKind::Day,
            4 => IntervalDsKind::DayToHour,
            5 => IntervalDsKind::DayToMinute,
            6 => IntervalDsKind::DayToSecond,
            7 => IntervalDsKind::Hour,
            8 => IntervalDsKind::HourToMinute,
            9 => IntervalDsKind::HourToSecond,
            10 => IntervalDsKind::Minute,
            11 => IntervalDsKind::MinuteToSecond,
            12 => IntervalDsKind::Second,
            _ => return None,
        };
        let raw = [i32at(0), i32at(4), i32at(8), i32at(12), i32at(16)];
        // A negative interval negates every field on the wire.
        let negative = raw.iter().any(|&v| v < 0);
        Some(Self {
            days: mag(raw[0]),
            hours: mag(raw[1]),
            minutes: mag(raw[2]),
            seconds: mag(raw[3]),
            micros: mag(raw[4]),
            negative,
            kind,
            lead_scale: (b[20] >> 4) & 0x0F,
            sec_scale: b[20] & 0x0F,
        })
    }

    /// Total length in microseconds (`days*86400 + hours*3600 + minutes*60 +
    /// seconds` seconds plus the fraction), negative when the interval is.
    pub fn total_micros(&self) -> i64 {
        let secs = i64::from(self.days) * 86_400
            + i64::from(self.hours) * 3_600
            + i64::from(self.minutes) * 60
            + i64::from(self.seconds);
        let total = secs * 1_000_000 + i64::from(self.micros);
        if self.negative { -total } else { total }
    }
}

impl fmt::Display for IntervalDs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lead = self.lead_scale as usize;
        let sec = self.sec_scale as usize;
        let d = pad(self.days.unsigned_abs().to_string(), lead);
        let h = pad(self.hours.unsigned_abs().to_string(), lead);
        let m = pad(self.minutes.unsigned_abs().to_string(), lead);
        let s = pad(self.seconds.unsigned_abs().to_string(), lead);
        let h2 = format!("{:02}", self.hours);
        let m2 = format!("{:02}", self.minutes);
        let s2 = format!("{:02}", self.seconds);
        let frac = micros_text(self.micros, sec);
        let text = match self.kind {
            IntervalDsKind::Day => format!("'{d}' DAY({lead})"),
            IntervalDsKind::DayToHour => format!("'{d} {h2}' DAY({lead}) TO HOUR"),
            IntervalDsKind::DayToMinute => format!("'{d} {h2}:{m2}' DAY({lead}) TO MINUTE"),
            IntervalDsKind::DayToSecond => {
                format!("'{d} {h2}:{m2}:{s2}{frac}' DAY({lead}) TO SECOND({sec})")
            }
            IntervalDsKind::Hour => format!("'{h}' HOUR({lead})"),
            IntervalDsKind::HourToMinute => format!("'{h}:{m2}' HOUR({lead}) TO MINUTE"),
            IntervalDsKind::HourToSecond => {
                format!("'{h}:{m2}:{s2}{frac}' HOUR({lead}) TO SECOND({sec})")
            }
            IntervalDsKind::Minute => format!("'{m}' MINUTE({lead})"),
            IntervalDsKind::MinuteToSecond => {
                format!("'{m}:{s2}{frac}' MINUTE({lead}) TO SECOND({sec})")
            }
            IntervalDsKind::Second => format!("'{s}{frac}' SECOND({lead}, {sec})"),
        };
        let sign = if self.negative { "-" } else { "" };
        write!(f, "INTERVAL {sign}{text}")
    }
}

/// Left-pad with zeros to `width` when shorter (go-dm leadScale rule).
fn pad(s: String, width: usize) -> String {
    if s.len() >= width {
        return s;
    }
    let mut out = String::with_capacity(width);
    for _ in s.len()..width {
        out.push('0');
    }
    out.push_str(&s);
    out
}

/// Fraction as text: six digits zero-filled, cut to the declared precision
/// (go-dm getMsecString); empty when the precision is 0.
fn micros_text(micros: i32, sec_scale: usize) -> String {
    if sec_scale == 0 {
        return String::new();
    }
    let six = format!("{:06}", micros.unsigned_abs());
    format!(".{}", &six[..sec_scale.min(6)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured cells: INTERVAL '1-2' YEAR TO MONTH, INTERVAL '100-11'
    /// YEAR(3) TO MONTH, INTERVAL '14' MONTH and their negatives.
    const YM: [u8; 12] = [1, 0, 0, 0, 2, 0, 0, 0, 0x26, 1, 0, 0];
    const YM3: [u8; 12] = [100, 0, 0, 0, 11, 0, 0, 0, 0x36, 1, 0, 0];
    const MO_NEG: [u8; 12] = [0, 0, 0, 0, 0xF2, 0xFF, 0xFF, 0xFF, 0x26, 2, 0, 0];

    #[test]
    fn year_month_text_matches_go_dm() {
        assert_eq!(IntervalYm::from_bytes(&YM).unwrap().to_string(), "INTERVAL '01-02' YEAR(2) TO MONTH");
        assert_eq!(IntervalYm::from_bytes(&YM3).unwrap().to_string(), "INTERVAL '100-11' YEAR(3) TO MONTH");
        let mo = IntervalYm::from_bytes(&MO_NEG).unwrap();
        assert_eq!(mo.to_string(), "INTERVAL -'14' MONTH(2)");
        assert_eq!(mo.total_months(), -14);
    }

    #[test]
    fn day_second_text_matches_go_dm() {
        // INTERVAL '2 03:04:05.678901' DAY TO SECOND
        let mut v = vec![0u8; 24];
        v[0..4].copy_from_slice(&2i32.to_le_bytes());
        v[4..8].copy_from_slice(&3i32.to_le_bytes());
        v[8..12].copy_from_slice(&4i32.to_le_bytes());
        v[12..16].copy_from_slice(&5i32.to_le_bytes());
        v[16..20].copy_from_slice(&678_901i32.to_le_bytes());
        v[20] = 0x26;
        v[21] = 6;
        let x = IntervalDs::from_bytes(&v).unwrap();
        assert_eq!(x.to_string(), "INTERVAL '02 03:04:05.678901' DAY(2) TO SECOND(6)");
        assert_eq!(x.total_micros(), 2 * 86_400_000_000 + 3 * 3_600_000_000 + 4 * 60_000_000 + 5_000_000 + 678_901);
    }

    #[test]
    fn negative_interval_keeps_sign_once() {
        // INTERVAL '-3 05' DAY TO HOUR — every field negated on the wire.
        let mut v = vec![0u8; 24];
        v[0..4].copy_from_slice(&(-3i32).to_le_bytes());
        v[4..8].copy_from_slice(&(-5i32).to_le_bytes());
        v[20] = 0x26;
        v[21] = 4;
        let x = IntervalDs::from_bytes(&v).unwrap();
        assert_eq!(x.to_string(), "INTERVAL -'03 05' DAY(2) TO HOUR");
        assert!(x.total_micros() < 0);
    }

    #[test]
    fn second_precision_zero_omits_fraction() {
        let mut v = vec![0u8; 24];
        v[12..16].copy_from_slice(&11i32.to_le_bytes());
        v[20] = 0x20;
        v[21] = 12;
        let x = IntervalDs::from_bytes(&v).unwrap();
        assert_eq!(x.to_string(), "INTERVAL '11' SECOND(2, 0)");
        v[20] = 0x26;
        assert_eq!(IntervalDs::from_bytes(&v).unwrap().to_string(), "INTERVAL '11.000000' SECOND(2, 6)");
    }

    #[test]
    fn truncated_cells_are_rejected() {
        assert!(IntervalYm::from_bytes(&[0u8; 9]).is_none());
        assert!(IntervalDs::from_bytes(&[0u8; 21]).is_none());
        let mut bad = YM;
        bad[9] = 9;
        assert!(IntervalYm::from_bytes(&bad).is_none());
    }
}
