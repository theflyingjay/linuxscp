//! Reading the long listings of the server's `ls`.
//!
//! One line per file: type and permissions, link count, owner, group, size,
//! modification time, name. The columns up to the time are split on spaces;
//! the time comes in one of two shapes; the name is what is left of the
//! line, spaces and all.

/// Which options the server's `ls` takes on top of `-lan`, as found out
/// when the session connects, and so what its lines look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Format {
    /// `-b`: names are printed with C-style escapes, which makes any name
    /// one unambiguous line whatever bytes it holds. GNU and BSD have the
    /// option; BusyBox does not, and prints `?` for what it will not show.
    pub escaped: bool,
    /// `--full-time`: times are printed to the second with their offset
    /// from UTC, rather than in the short form POSIX describes.
    pub full_time: bool,
}

/// One line of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Line {
    /// The first character: `d` for a directory, `l` for a symbolic link,
    /// `-` for a regular file, and so on.
    pub kind: u8,
    /// Permission bits: the low 12 bits of the mode.
    pub mode: u32,
    /// Owner and group as printed: numeric ids, given `-n`.
    pub owner: String,
    pub group: String,
    pub size: u64,
    /// Modification time in seconds since the epoch.
    pub mtime: i64,
    pub name: String,
    /// Where a symbolic link points.
    pub target: Option<String>,
}

const ARROW: &[u8] = b" -> ";
const DAY: i64 = 24 * 60 * 60;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

impl Format {
    /// Every format, the most exact first.
    pub(super) const CANDIDATES: [Format; 4] = [
        Format {
            escaped: true,
            full_time: true,
        },
        Format {
            escaped: false,
            full_time: true,
        },
        Format {
            escaped: true,
            full_time: false,
        },
        Format {
            escaped: false,
            full_time: false,
        },
    ];

    /// The options that make `ls -lan` print this format.
    pub(super) fn options(self) -> &'static str {
        match (self.escaped, self.full_time) {
            (true, true) => "-b --full-time",
            (false, true) => "--full-time",
            (true, false) => "-b",
            (false, false) => "",
        }
    }

    /// Read one line of a listing. `None` for a line that does not describe
    /// a file: the `total` at the top, a complaint that got in between, a
    /// file `ls` could list but not examine.
    ///
    /// `now`, in seconds since the epoch, settles which year a short-form
    /// time belongs to.
    pub(super) fn parse(self, line: &[u8], now: i64) -> Option<Line> {
        let mut columns = Columns(line);
        let mode = columns.next()?;
        if mode.len() < 10 || !mode[1..10].iter().all(|c| b"rwx-sStTlL".contains(c)) {
            return None;
        }
        let kind = mode[0];
        if kind != b'-' && !kind.is_ascii_alphabetic() {
            return None;
        }
        number::<u64>(columns.next()?)?; // link count
        let owner = text(columns.next()?);
        let group = text(columns.next()?);
        let size = columns.next()?;
        let size = if size.ends_with(b",") {
            // A device has its major and minor numbers where the size is.
            columns.next()?;
            0
        } else if size.contains(&b',') {
            0
        } else {
            number(size)?
        };
        let time = [columns.next()?, columns.next()?, columns.next()?];
        let mtime = if self.full_time {
            full_time(time)?
        } else {
            short_time(time, now)?
        };
        // One space ends the time. Any more belong to the name.
        let name = columns
            .0
            .strip_prefix(b" ")
            .filter(|name| !name.is_empty())?;

        let (name, target) = if kind == b'l' {
            self.split_link(name, size)
        } else {
            (name, None)
        };
        let decode = |bytes: &[u8]| {
            if self.escaped {
                text(&unescape(bytes))
            } else {
                text(bytes)
            }
        };
        Some(Line {
            kind,
            mode: permission_bits(&mode[1..10]),
            owner,
            group,
            size,
            mtime,
            name: decode(name),
            target: target.map(decode),
        })
    }

    /// Split `name -> target`, as a symbolic link is printed.
    fn split_link(self, field: &[u8], size: u64) -> (&[u8], Option<&[u8]>) {
        // A link's size is the length of its target, which says where the
        // arrow is even when the name has one of its own. Escapes change
        // the lengths, but with them a name has no bare arrow: its spaces
        // are escaped.
        let by_size = usize::try_from(size)
            .ok()
            .filter(|&size| size > 0 && !self.escaped)
            .and_then(|size| field.len().checked_sub(size + ARROW.len()))
            .filter(|&at| at > 0 && field[at..].starts_with(ARROW));
        let first = || {
            field
                .windows(ARROW.len())
                .position(|window| window == ARROW)
        };
        match by_size.or_else(first) {
            Some(at) => (&field[..at], Some(&field[at + ARROW.len()..])),
            None => (field, None),
        }
    }
}

/// The space-separated columns of a line.
struct Columns<'a>(&'a [u8]);

impl<'a> Iterator for Columns<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let start = self.0.iter().position(|&b| b != b' ')?;
        let rest = &self.0[start..];
        let end = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
        self.0 = &rest[end..];
        Some(&rest[..end])
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn number<T: std::str::FromStr>(digits: &[u8]) -> Option<T> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// The nine permission characters as mode bits. `s` and `t` stand for an
/// execute bit together with setuid, setgid or sticky; `S` and `T` for the
/// latter alone.
fn permission_bits(characters: &[u8]) -> u32 {
    let mut mode = 0;
    for (index, &character) in characters.iter().enumerate() {
        let bit = 0o400 >> index;
        let special = [0o4000, 0o2000, 0o1000][index / 3];
        mode |= match character {
            b'r' | b'w' | b'x' => bit,
            b's' | b't' => bit | special,
            b'S' | b'T' => special,
            _ => 0,
        };
    }
    mode
}

/// `2026-11-24 06:59:51.574111627 +0000`; not every `ls` has the fraction.
fn full_time([date, clock, zone]: [&[u8]; 3]) -> Option<i64> {
    let mut date = std::str::from_utf8(date).ok()?.splitn(3, '-');
    let year = date.next()?.parse().ok()?;
    let month = date.next()?.parse().ok()?;
    let day = date.next()?.parse().ok()?;

    let clock = std::str::from_utf8(clock).ok()?;
    let mut clock = clock.split_once('.').map_or(clock, |(whole, _)| whole);
    let mut seconds = 0i64;
    for _ in 0..3 {
        let (part, rest) = clock.split_once(':').unwrap_or((clock, ""));
        seconds = seconds * 60 + i64::from(part.parse::<u8>().ok()?);
        clock = rest;
    }

    let (sign, offset) = match zone.split_first()? {
        (b'+', offset) => (1, offset),
        (b'-', offset) => (-1, offset),
        _ => return None,
    };
    if offset.len() != 4 {
        return None;
    }
    let offset = sign * (number::<i64>(&offset[..2])? * 3600 + number::<i64>(&offset[2..])? * 60);

    Some(days_from_civil(year, month, day)? * DAY + seconds - offset)
}

/// `Nov 24 06:59` for a recent file, `Apr 19  2025` for any other. The
/// shell that ran `ls` set the C locale and UTC, so the month is English
/// and the time needs no offset.
fn short_time([month, day, last]: [&[u8]; 3], now: i64) -> Option<i64> {
    let month = MONTHS.iter().position(|name| name.as_bytes() == month)? as u32 + 1;
    let day = number(day)?;
    let last = std::str::from_utf8(last).ok()?;
    let Some((hour, minute)) = last.split_once(':') else {
        return Some(days_from_civil(last.parse().ok()?, month, day)? * DAY);
    };
    let seconds =
        i64::from(hour.parse::<u8>().ok()?) * 3600 + i64::from(minute.parse::<u8>().ok()?) * 60;
    // No year is given for the last six months or so: it is the latest one
    // that does not put the file in the future. The estimate of the
    // current year can be one off around New Year, hence three to try.
    let about = 1970 + now.div_euclid(31_556_952);
    [about + 1, about, about - 1]
        .into_iter()
        .filter_map(|year| Some(days_from_civil(year, month, day)? * DAY + seconds))
        .find(|&time| time <= now + DAY)
}

/// Days from 1970-01-01 to the given date of the Gregorian calendar, by
/// Howard Hinnant's `days_from_civil`. `None` for a date that does not
/// exist.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0 || day > days_in_month {
        return None;
    }
    // Years start in March here, which puts the leap day at their end.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_from_march + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

/// Undo the escapes of `ls -b`: a backslash and up to three octal digits,
/// a backslash and one of C's letters (`\n`, `\t`, ...), or a backslash and
/// a character that then stands for itself (`\ `, `\\`).
fn unescape(escaped: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(escaped.len());
    let mut bytes = escaped.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let Some(escape) = bytes.next() else {
            out.push(byte);
            break;
        };
        out.push(match escape {
            b'0'..=b'7' => {
                let mut value = u32::from(escape - b'0');
                for _ in 0..2 {
                    let Some(digit) = bytes.next_if(|digit| (b'0'..=b'7').contains(digit)) else {
                        break;
                    };
                    value = value * 8 + u32::from(digit - b'0');
                }
                value as u8
            }
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            other => other,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-24 07:41:56 UTC, when the listings below were made.
    const NOW: i64 = 1_795_506_116;

    const GNU: Format = Format {
        escaped: true,
        full_time: true,
    };
    const BUSYBOX: Format = Format {
        escaped: false,
        full_time: true,
    };
    const POSIX: Format = Format {
        escaped: false,
        full_time: false,
    };

    fn parse(format: Format, line: &str) -> Line {
        format
            .parse(line.as_bytes(), NOW)
            .unwrap_or_else(|| panic!("should parse: {line}"))
    }

    /// `ls -lanb --full-time` of GNU coreutils 9.7, on a directory made to
    /// be awkward.
    #[test]
    fn gnu_listing() {
        let listing = r#"total 0
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 \ leading\ space
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 -dash
drwxrwxr-x 3 1000 1000 440 2026-11-24 06:59:59.718249239 +0000 .
drwxrwxr-x 3 1000 1000  80 2026-11-24 07:00:46.319035781 +0000 ..
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 arrow\ ->\ fake
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 back\\slash
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 caf\303\251.txt
lrwxrwxrwx 1 1000 1000   7 2026-11-24 06:59:51.570111559 +0000 dangling -> nowhere
prw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:51.574111627 +0000 fifo
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 latin1-\351.txt
lrwxrwxrwx 1 1000 1000  13 2026-11-24 06:59:51.570111559 +0000 link\ ->\ arrow -> arrow\ ->\ fake
lrwxrwxrwx 1 1000 1000   4 2026-11-24 06:59:51.570111559 +0000 link\ to\ dir -> /tmp
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 new\nline
-rwsr-xr-x 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 plain.txt
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 quote"double
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 quote'single
drwxrwxrwt 2 1000 1000  40 2026-11-24 06:59:51.574111627 +0000 subdir
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 tab\there
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 two\ \ spaces
-rw-rw-r-- 1 1000 1000   0 2026-11-24 06:59:59.718249239 +0000 \344\270\255\346\226\207.txt"#;
        let lines: Vec<Line> = listing
            .lines()
            .filter_map(|line| GNU.parse(line.as_bytes(), NOW))
            .collect();
        let names: Vec<&str> = lines.iter().map(|line| line.name.as_str()).collect();
        assert_eq!(
            names,
            [
                " leading space",
                "-dash",
                ".",
                "..",
                "arrow -> fake",
                "back\\slash",
                "café.txt",
                "dangling",
                "fifo",
                // Not UTF-8 on the server; shown the way the rest of the
                // program shows such names.
                "latin1-\u{fffd}.txt",
                "link -> arrow",
                "link to dir",
                "new\nline",
                "plain.txt",
                "quote\"double",
                "quote'single",
                "subdir",
                "tab\there",
                "two  spaces",
                "中文.txt",
            ]
        );
        // On a line of its own here, where the space that ends the name
        // cannot be mistaken for stray white space.
        let trailing =
            "-rw-rw-r-- 1 1000 1000 0 2026-11-24 06:59:59.718249239 +0000 trailing\\ space\\ ";
        assert_eq!(parse(GNU, trailing).name, "trailing space ");

        let named = |name: &str| lines.iter().find(|line| line.name == name).unwrap();
        let dir = named(".");
        assert_eq!((dir.kind, dir.mode, dir.size), (b'd', 0o775, 440));
        assert_eq!((dir.owner.as_str(), dir.group.as_str()), ("1000", "1000"));
        assert_eq!(dir.mtime, 1_795_503_599);
        assert_eq!(named("plain.txt").mode, 0o4755);
        assert_eq!(named("subdir").mode, 0o1777);
        assert_eq!(named("fifo").kind, b'p');

        let link = named("link -> arrow");
        assert_eq!(link.kind, b'l');
        assert_eq!(link.target.as_deref(), Some("arrow -> fake"));
        assert_eq!(link.mtime, 1_795_503_591);
        assert_eq!(named("dangling").target.as_deref(), Some("nowhere"));
        assert_eq!(named("link to dir").target.as_deref(), Some("/tmp"));
        // Only links have targets, whatever a name looks like.
        assert_eq!(named("arrow -> fake").target, None);
    }

    /// Single entries (`-d`), where GNU pads the columns differently, and
    /// what stands in for a size on a device.
    #[test]
    fn gnu_single_entries() {
        let null = parse(
            GNU,
            "crw-rw-rw-    1 0 0   1, 3 2026-11-16 16:31:30.721696545 +0000 /dev/null",
        );
        assert_eq!((null.kind, null.mode, null.size), (b'c', 0o666, 0));
        assert_eq!(null.name, "/dev/null");
        assert_eq!(null.mtime, 1_794_846_690);

        let passwd = parse(
            GNU,
            "-rwsr-xr-x    1 0 0 118168 2025-04-19 10:20:28.000000000 +0000 /usr/bin/passwd",
        );
        assert_eq!((passwd.mode, passwd.size), (0o4755, 118_168));
        assert_eq!(passwd.mtime, 1_745_058_028);

        // A link in /proc has no size to locate its arrow by.
        let own = parse(
            GNU,
            "lrwxrwxrwx    1 0 0      0 2026-11-16 16:31:25.652000000 +0000 /proc/self -> 4242",
        );
        assert_eq!(own.name, "/proc/self");
        assert_eq!(own.target.as_deref(), Some("4242"));

        // A mark for an ACL or a security context after the permissions.
        let marked = parse(
            GNU,
            "drwxr-xr-x+ 2 0 0 4096 2026-11-24 06:59:59.000000000 +0000 shared",
        );
        assert_eq!((marked.kind, marked.mode), (b'd', 0o755));
    }

    /// Times with an offset from UTC count from the same epoch.
    #[test]
    fn full_times_honour_their_offset() {
        let at = |zone: &str| {
            parse(
                GNU,
                &format!("-rw-r--r-- 1 0 0 0 2026-11-24 06:59:59.5 {zone} f"),
            )
            .mtime
        };
        assert_eq!(at("+0000"), 1_795_503_599);
        assert_eq!(at("-0500"), 1_795_521_599);
        assert_eq!(at("+0530"), 1_795_483_799);
    }

    /// BusyBox 1.37: `--full-time` without a fraction, wider columns, and
    /// names as they are except for the bytes it replaces with `?`.
    #[test]
    fn busybox_listing() {
        let listing = "total 0
-rw-rw-r--    1 1000     1000             0 2026-11-24 06:59:59 +0000  leading space
drwxrwxr-x    3 1000     1000           440 2026-11-24 06:59:59 +0000 .
-rw-rw-r--    1 1000     1000             0 2026-11-24 06:59:59 +0000 arrow -> fake
-rw-rw-r--    1 1000     1000             0 2026-11-24 06:59:59 +0000 caf??.txt
lrwxrwxrwx    1 1000     1000            13 2026-11-24 06:59:51 +0000 link -> arrow -> arrow -> fake
lrwxrwxrwx    1 1000     1000             4 2026-11-24 06:59:51 +0000 link to dir -> /tmp
-rw-rw-r--    1 1000     1000             0 2026-11-24 06:59:59 +0000 two  spaces
crw-rw-rw-    1 0        0           1,   3 2026-11-16 16:31:30 +0000 null";
        let lines: Vec<Line> = listing
            .lines()
            .filter_map(|line| BUSYBOX.parse(line.as_bytes(), NOW))
            .collect();
        let names: Vec<&str> = lines.iter().map(|line| line.name.as_str()).collect();
        assert_eq!(
            names,
            [
                " leading space",
                ".",
                "arrow -> fake",
                "caf??.txt",
                "link -> arrow",
                "link to dir",
                "two  spaces",
                "null",
            ]
        );
        assert_eq!(lines[1].mtime, 1_795_503_599);
        // The link's size (13) is the length of its target, which tells
        // its arrow from the one in its name.
        assert_eq!(lines[4].target.as_deref(), Some("arrow -> fake"));
        assert_eq!(lines[5].target.as_deref(), Some("/tmp"));
        assert_eq!((lines[7].kind, lines[7].size), (b'c', 0));

        let trailing =
            "-rw-rw-r--    1 1000     1000             0 2026-11-24 06:59:59 +0000 trailing space ";
        assert_eq!(parse(BUSYBOX, trailing).name, "trailing space ");
    }

    /// The short form: no seconds, and a year only for files that are not
    /// recent.
    #[test]
    fn posix_times() {
        let recent = parse(
            POSIX,
            "-rwsr-xr-x    1 1000     1000             0 Nov 24 06:59 plain.txt",
        );
        assert_eq!(recent.mtime, 1_795_503_540);
        let earlier_this_year = parse(POSIX, "-rw-r--r-- 1    0    0      6 Jul  9 14:59 hostname");
        assert_eq!(earlier_this_year.mtime, 1_783_609_140);
        let old = parse(POSIX, "-rwsr-xr-x 1    0    0 118168 Apr 19  2025 passwd");
        assert_eq!((old.mtime, old.name.as_str()), (1_745_020_800, "passwd"));

        // A month and day that have yet to come this year were last year's.
        let last_december = parse(POSIX, "-rw-r--r-- 1 0 0 1 Dec 31 23:30 f");
        assert_eq!(last_december.mtime, 1_767_223_800);
        // A clock a little ahead of this one does not make it last year.
        let ahead = POSIX
            .parse(b"-rw-r--r-- 1 0 0 1 Jan  1 00:30 f", 1_767_223_800)
            .unwrap();
        assert_eq!(ahead.mtime, 1_767_227_400);
        // Only a leap year has the day: seen in March 2024, it is that
        // year's and not the year before's.
        let leap_day = POSIX
            .parse(b"-rw-r--r-- 1 0 0 1 Feb 29 12:00 f", 1_710_460_800)
            .unwrap();
        assert_eq!(leap_day.mtime, 1_709_208_000);
    }

    #[test]
    fn what_is_not_a_file_line() {
        for line in [
            "",
            "total 12",
            "ls: cannot access '/tmp/x/.': Permission denied",
            // What ls prints for a file it could not examine.
            "-????????? ? ? ? ?                                   ? f",
            // A time in neither shape.
            "-rw-r--r-- 1 0 0 1 24. Nov 06:59 f",
            "-rw-r--r-- 1 0 0 1 2026-11-24 06:59:59 f g",
            "-rw-r--r-- 1 0 0 1 2026-02-30 06:59:59 +0000 f",
            // No name.
            "-rw-r--r-- 1 0 0 1 2026-11-24 06:59:59 +0000",
            "-rw-r--r-- 1 0 0 1 2026-11-24 06:59:59 +0000 ",
        ] {
            assert_eq!(GNU.parse(line.as_bytes(), NOW), None, "{line:?}");
        }
        assert_eq!(POSIX.parse(b"-rw-r--r-- 1 0 0 1 Nev 24 06:59 f", NOW), None);
    }

    #[test]
    fn escapes_are_undone() {
        assert_eq!(unescape(br"plain"), b"plain");
        assert_eq!(unescape(br#"a\ b\\c\"d"#), b"a b\\c\"d");
        assert_eq!(unescape(br"\a\b\f\n\r\t\v"), b"\x07\x08\x0c\n\r\t\x0b");
        assert_eq!(unescape(br"\303\251\0401\7"), b"\xc3\xa9 1\x07");
        // A lone backslash at the end has nothing to escape.
        assert_eq!(unescape(br"end\"), b"end\\");
    }

    #[test]
    fn dates_become_days() {
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert_eq!(days_from_civil(2000, 3, 1), Some(951_868_800 / DAY));
        assert_eq!(days_from_civil(1969, 12, 31), Some(-1));
        assert_eq!(days_from_civil(2024, 2, 29), Some(1_709_164_800 / DAY));
        assert_eq!(days_from_civil(2025, 2, 29), None);
        assert_eq!(days_from_civil(2026, 13, 1), None);
        assert_eq!(days_from_civil(2026, 4, 31), None);
        assert_eq!(days_from_civil(2026, 4, 0), None);
    }

    #[test]
    fn every_format_has_its_options() {
        let options: Vec<&str> = Format::CANDIDATES.iter().map(|f| f.options()).collect();
        assert_eq!(options, ["-b --full-time", "--full-time", "-b", ""]);
    }
}
