//! Command-line parsing. Seven flags do not justify a parser dependency.

use std::path::PathBuf;

pub const DEFAULT_URL: &str = "https://www.tiktok.com/";

pub const USAGE: &str = "\
kramer - blazing-fast bulk remover for your TikTok reposts

USAGE:
    kramer [OPTIONS]

On first run it asks whether your TikTok account signs in with Google. If yes,
it first opens an ordinary browser window (Google blocks sign-in in automated
browsers): sign in there, then close it. The answer and your login are kept in
kramer's profile, so later runs open straight into your logged-in session.
It then asks how far back to go (or take --until). In the controlled window
kramer opens your profile and Reposts tab, loads your repost history back to
that date and removes it, newest first. The on-page button turns green
(ACTIVE); click it to pause or resume.

OPTIONS:
    --until <DATE>     Remove reposts back to this date (YYYY-MM or
                       YYYY-MM-DD, e.g. 2025-04) and keep older ones
                       (default: ask; without a terminal: remove all)
    --login            Sign in again in a normal window (session expired,
                       other account); Google sign-in works there
    --browser <PATH>   Chrome, Edge or Brave executable (default: auto-detect)
    --profile <DIR>    Browser profile dir; your login is kept here between runs
                       (default: per-user data dir/kramer/profile)
    --url <URL>        Page to open first (default: https://www.tiktok.com/)
    --headless         Run the browser without a window (automation/CI)
    --once             Exit (and close the browser kramer launched) after one
                       sweep; exit code 2 if any repost could not be removed
    -h, --help         Print this help
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub browser: Option<PathBuf>,
    pub profile: Option<PathBuf>,
    pub url: String,
    /// Remove reposts back to this date (unix seconds, UTC midnight).
    pub until: Option<i64>,
    pub headless: bool,
    pub once: bool,
    pub login: bool,
    pub help: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            browser: None,
            profile: None,
            url: DEFAULT_URL.to_owned(),
            until: None,
            headless: false,
            once: false,
            login: false,
            help: false,
        }
    }
}

/// Parses arguments (without the program name). Accepts `--flag value` and
/// `--flag=value`.
pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Args, String> {
    let mut out = Args::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_owned(), Some(v.to_owned())),
            _ => (arg, None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--browser" => out.browser = Some(value()?.into()),
            "--profile" => out.profile = Some(value()?.into()),
            "--url" => out.url = value()?,
            "--until" => out.until = Some(parse_date(&value()?)?),
            "--headless" | "--once" | "--login" | "-h" | "--help" if inline.is_some() => {
                return Err(format!("{flag} takes no value"));
            }
            "--headless" => out.headless = true,
            "--once" => out.once = true,
            "--login" => out.login = true,
            "-h" | "--help" => out.help = true,
            other => return Err(format!("unknown argument `{other}` (see --help)")),
        }
    }
    if out.login && out.headless {
        return Err("--login needs a visible window; drop --headless".to_owned());
    }
    Ok(out)
}

/// A yes/no answer typed at the prompt; anything but y/yes means no.
pub fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// A date typed by the user, `YYYY-MM` (first of the month) or `YYYY-MM-DD`,
/// as unix seconds at UTC midnight.
pub fn parse_date(text: &str) -> Result<i64, String> {
    let bad = || format!("`{text}` is not a date like 2025-04 or 2025-04-15");
    let parts: Vec<&str> = text.trim().split('-').collect();
    let num = |s: &str, len: usize| {
        (s.len() == len && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<i64>().ok())
            .flatten()
    };
    let (y, m, d) = match parts.as_slice() {
        [y, m] => (num(y, 4), num(m, 2), Some(1)),
        [y, m, d] => (num(y, 4), num(m, 2), num(d, 2)),
        _ => return Err(bad()),
    };
    let (Some(y), Some(m), Some(d)) = (y, m, d) else {
        return Err(bad());
    };
    let days = days_from_civil(y, m, d);
    // Out-of-range parts (month 13, February 30) do not survive the round trip.
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || civil_from_days(days) != (y, m, d) {
        return Err(bad());
    }
    Ok(days * 86_400)
}

/// `YYYY-MM-DD` (UTC) of unix seconds `secs`.
pub fn day(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of `days_from_civil`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Args, String> {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn defaults() {
        assert_eq!(p(&[]).unwrap(), Args::default());
        assert_eq!(Args::default().url, DEFAULT_URL);
    }

    #[test]
    fn values_in_both_forms() {
        let a = p(&[
            "--browser",
            "C:\\b c\\chrome.exe",
            "--profile=/tmp/p",
            "--url",
            "http://x/@me",
            "--once",
            "--headless",
        ])
        .unwrap();
        assert_eq!(a.browser.unwrap(), PathBuf::from("C:\\b c\\chrome.exe"));
        assert_eq!(a.profile.unwrap(), PathBuf::from("/tmp/p"));
        assert_eq!(a.url, "http://x/@me");
        assert!(a.once && a.headless && !a.help);
    }

    #[test]
    fn inline_value_keeps_later_equals_signs() {
        assert_eq!(p(&["--url=https://t/?a=b"]).unwrap().url, "https://t/?a=b");
    }

    #[test]
    fn errors() {
        assert!(p(&["--url"]).unwrap_err().contains("needs a value"));
        assert!(p(&["--url="]).unwrap_err().contains("needs a value"));
        assert!(
            p(&["--fast"])
                .unwrap_err()
                .contains("unknown argument `--fast`")
        );
        assert!(p(&["--once=yes"]).unwrap_err().contains("takes no value"));
        assert!(
            p(&["--login", "--headless"])
                .unwrap_err()
                .contains("visible window")
        );
    }

    #[test]
    fn login_flag() {
        assert!(p(&["--login"]).unwrap().login);
        assert!(!p(&[]).unwrap().login);
    }

    #[test]
    fn yes_answers() {
        for yes in ["y", "Y\r\n", " yes\n", "YES"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "yeah", "y es"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }

    #[test]
    fn until_flag_and_dates() {
        // 2025-04-01T00:00:00Z
        assert_eq!(
            p(&["--until", "2025-04"]).unwrap().until,
            Some(1_743_465_600)
        );
        assert_eq!(
            p(&["--until=2025-04-15"]).unwrap().until,
            Some(1_744_675_200)
        );
        assert_eq!(parse_date(" 2024-02-29\n").unwrap(), 1_709_164_800);
        assert_eq!(parse_date("1970-01").unwrap(), 0);
        for bad in [
            "2025-13",
            "2025-00",
            "2025-02-30",
            "2023-02-29",
            "april",
            "2025-4",
            "25-04",
            "2025-04-1x",
            "",
        ] {
            assert!(parse_date(bad).is_err(), "{bad:?}");
        }
        assert!(p(&["--until", "soon"]).unwrap_err().contains("not a date"));
        assert_eq!(day(1_743_465_600), "2025-04-01");
        assert_eq!(day(1_709_164_800 + 86_399), "2024-02-29");
        assert_eq!(day(-1), "1969-12-31");
    }
}
