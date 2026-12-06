//! Locating, launching and re-attaching to a Chromium-based browser.
//!
//! kramer uses its own persistent profile directory: Chrome refuses remote
//! debugging on your default profile (since v136), and a dedicated profile
//! keeps your TikTok login between runs without touching your daily browser.
//!
//! Google refuses to sign anyone in inside a browser started for remote
//! debugging. [`login`] therefore opens the same profile as a completely
//! ordinary browser window (no debugging, no automation flags) for the
//! sign-in; the session cookies it stores are then used by the controlled
//! browser [`start`] launches afterwards.

use std::env;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// File Chrome writes into the profile dir once DevTools is listening:
/// line 1 is the port, line 2 the browser websocket path.
const ACTIVE_PORT_FILE: &str = "DevToolsActivePort";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_POLL: Duration = Duration::from_millis(15);
/// Instructions shown as the sign-in window's first tab.
const SIGN_IN_PAGE: &str = include_str!("sign_in.html");
/// How long a closing browser may keep the profile locked.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(15);
const LOCK_POLL: Duration = Duration::from_millis(100);
/// How long the profile must stay unlocked to count as released.
const LOCK_SETTLE: Duration = Duration::from_secs(1);
/// After the launched process exits, how long to wait for a relaunched
/// browser to take the profile before calling the launch failed.
const RELAUNCH_GRACE: Duration = Duration::from_secs(3);
/// File in the profile dir remembering how the user signs in to TikTok.
const SIGN_IN_CHOICE_FILE: &str = "kramer-sign-in";

/// The remembered answer to "does your account sign in with Google?", if
/// the user has answered it for this profile.
pub fn saved_sign_in_choice(profile: &Path) -> Option<bool> {
    match fs::read_to_string(profile.join(SIGN_IN_CHOICE_FILE))
        .ok()?
        .trim()
    {
        "google" => Some(true),
        "other" => Some(false),
        _ => None,
    }
}

pub fn save_sign_in_choice(profile: &Path, google: bool) -> std::io::Result<()> {
    fs::create_dir_all(profile)?;
    fs::write(
        profile.join(SIGN_IN_CHOICE_FILE),
        if google { "google\n" } else { "other\n" },
    )
}

pub struct Browser {
    pub port: u16,
    pub ws_path: String,
    /// The process kramer launched; `None` when it re-attached to a browser
    /// that was already running on this profile.
    pub child: Option<Child>,
}

/// Parses the contents of `DevToolsActivePort`. Returns `None` for partial
/// writes so callers can keep polling.
pub fn parse_active_port(contents: &str) -> Option<(u16, String)> {
    let mut lines = contents.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    (port != 0 && path.starts_with("/devtools/browser/")).then(|| (port, path.to_owned()))
}

/// Default profile dir: `%LOCALAPPDATA%\kramer\profile` on Windows,
/// `~/Library/Application Support/kramer/profile` on macOS,
/// `$XDG_DATA_HOME/kramer/profile` (or `~/.local/share/...`) elsewhere.
pub fn default_profile() -> PathBuf {
    let home = || env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(windows) {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library/Application Support"))
    } else {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".local/share")))
    };
    base.unwrap_or_else(env::temp_dir)
        .join("kramer")
        .join("profile")
}

/// Browser executables to try, most preferred first.
pub fn candidates() -> Vec<PathBuf> {
    if cfg!(windows) {
        const RELATIVE: [(&str, &str); 7] = [
            ("ProgramFiles", r"Google\Chrome\Application\chrome.exe"),
            ("ProgramFiles(x86)", r"Google\Chrome\Application\chrome.exe"),
            ("LOCALAPPDATA", r"Google\Chrome\Application\chrome.exe"),
            (
                "ProgramFiles",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
            ),
            (
                "LOCALAPPDATA",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
            ),
            (
                "ProgramFiles(x86)",
                r"Microsoft\Edge\Application\msedge.exe",
            ),
            ("ProgramFiles", r"Microsoft\Edge\Application\msedge.exe"),
        ];
        RELATIVE
            .iter()
            .filter_map(|(var, rel)| env::var_os(var).map(|base| Path::new(&base).join(rel)))
            .collect()
    } else if cfg!(target_os = "macos") {
        [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ]
        .iter()
        .map(PathBuf::from)
        .collect()
    } else {
        const NAMES: [&str; 6] = [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "brave-browser",
            "microsoft-edge",
        ];
        let dirs: Vec<PathBuf> = env::var_os("PATH")
            .map(|p| env::split_paths(&p).collect())
            .unwrap_or_default();
        NAMES
            .iter()
            .flat_map(|n| dirs.iter().map(move |d| d.join(n)))
            .collect()
    }
}

pub fn find_browser() -> Option<PathBuf> {
    candidates().into_iter().find(|p| p.is_file())
}

pub fn launch_args(profile: &Path, url: &str, headless: bool) -> Vec<String> {
    let mut args = vec![
        // Port 0: Chrome picks a free port and reports it in DevToolsActivePort.
        "--remote-debugging-port=0".to_owned(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        // Wide enough that TikTok shows the side panel holding the repost button.
        "--window-size=1600,1000".to_owned(),
        // Videos flash by at full speed; nobody wants that audio.
        "--mute-audio".to_owned(),
        // Keep timers, rendering and input at full speed when the window is
        // in the background, covered or minimised.
        "--disable-background-timer-throttling".to_owned(),
        "--disable-backgrounding-occluded-windows".to_owned(),
        "--disable-renderer-backgrounding".to_owned(),
        "--disable-features=CalculateNativeWinOcclusion".to_owned(),
        // Without this Chrome reports navigator.webdriver = true whenever
        // DevTools is enabled, and TikTok then hides the Reposts tab.
        "--disable-blink-features=AutomationControlled".to_owned(),
    ];
    if headless {
        args.push("--headless=new".to_owned());
    }
    args.push(url.to_owned());
    args
}

/// DevTools endpoint of a kramer browser already running on `profile`.
pub fn running(profile: &Path) -> Option<(u16, String)> {
    let (port, ws_path) = fs::read_to_string(profile.join(ACTIVE_PORT_FILE))
        .ok()
        .as_deref()
        .and_then(parse_active_port)?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(250))
        .is_ok()
        .then_some((port, ws_path))
}

/// Whether a browser process (debugging or not) currently holds `profile`.
/// Chrome keeps `lockfile` open without sharing on Windows and maintains a
/// `SingletonLock` symlink elsewhere.
pub fn profile_in_use(profile: &Path) -> bool {
    if cfg!(windows) {
        let lock = profile.join("lockfile");
        lock.exists() && fs::OpenOptions::new().append(true).open(&lock).is_err()
    } else {
        fs::symlink_metadata(profile.join("SingletonLock")).is_ok()
    }
}

/// Waits until `profile` is (`held`) or is not (`!held`) locked by a browser.
/// "Not locked" must hold for [`LOCK_SETTLE`]: a browser relaunching itself
/// can drop the lock for a moment. `None` waits forever. Returns whether the
/// state was reached.
fn wait_for_lock(profile: &Path, held: bool, timeout: Option<Duration>) -> bool {
    let deadline = timeout.map(|t| Instant::now() + t);
    let settle = if held { Duration::ZERO } else { LOCK_SETTLE };
    let mut since: Option<Instant> = None;
    loop {
        if profile_in_use(profile) == held {
            if since.get_or_insert_with(Instant::now).elapsed() >= settle {
                return true;
            }
        } else {
            since = None;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        sleep(LOCK_POLL);
    }
}

/// Blocks until no browser holds `profile` (e.g. the user closes a leftover
/// sign-in window).
pub fn wait_until_released(profile: &Path) {
    wait_for_lock(profile, false, None);
}

fn resolve(exe: Option<&Path>) -> Result<PathBuf, String> {
    exe.map(Path::to_path_buf)
        .or_else(find_browser)
        .ok_or_else(|| "no Chrome, Brave or Edge found; pass --browser <path>".to_owned())
}

/// Arguments for the sign-in window: just the profile and the pages to open,
/// nothing that makes it look (or be) automated.
pub fn login_args(profile: &Path, urls: &[String]) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
    ];
    args.extend(urls.iter().cloned());
    args
}

/// `file://` URL for a local path (Chrome wants forward slashes and
/// percent-escaped spaces).
pub fn file_url(path: &Path) -> String {
    let raw = path.display().to_string().replace('\\', "/");
    let mut url = String::from(if raw.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for c in raw.chars() {
        match c {
            ' ' => url.push_str("%20"),
            '#' => url.push_str("%23"),
            '%' => url.push_str("%25"),
            c => url.push(c),
        }
    }
    url
}

/// Opens `profile` in an ordinary browser window for signing in (Google
/// sign-in works there) and blocks until the user closes it.
///
/// The window is followed through the profile lock, not through the process
/// kramer started: Chrome launched from an elevated (administrator) terminal
/// relaunches itself un-elevated, and the process kramer spawned exits at once
/// while the real window lives on.
pub fn login(exe: Option<&Path>, profile: &Path) -> Result<(), String> {
    fs::create_dir_all(profile)
        .map_err(|e| format!("cannot create profile dir {}: {e}", profile.display()))?;
    if !wait_for_lock(profile, false, Some(RELEASE_TIMEOUT)) {
        return Err(format!(
            "the kramer profile is open in another browser window; close it and run kramer again ({})",
            profile.display()
        ));
    }
    let exe = resolve(exe)?;
    // First tab: what to do in this window (its title reads "close this
    // window when signed in"); its button opens the TikTok login tab.
    let guide = profile.join("kramer-sign-in.html");
    fs::write(&guide, SIGN_IN_PAGE)
        .map_err(|e| format!("cannot write {}: {e}", guide.display()))?;
    let mut child = Command::new(&exe)
        .args(login_args(profile, &[file_url(&guide)]))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
    if !wait_for_lock(profile, true, Some(STARTUP_TIMEOUT)) {
        let _ = child.kill();
        return Err(format!(
            "{} did not open a window within {STARTUP_TIMEOUT:?}",
            exe.display()
        ));
    }
    // Until the user closes the window (no time limit: signing in takes as
    // long as it takes).
    wait_for_lock(profile, false, None);
    let _ = child.wait();
    Ok(())
}

/// Re-attaches to the browser already running on `profile`, or launches one
/// and waits until its DevTools endpoint is up.
pub fn start(
    exe: Option<&Path>,
    profile: &Path,
    url: &str,
    headless: bool,
) -> Result<Browser, String> {
    fs::create_dir_all(profile)
        .map_err(|e| format!("cannot create profile dir {}: {e}", profile.display()))?;
    if let Some((port, ws_path)) = running(profile) {
        return Ok(Browser {
            port,
            ws_path,
            child: None,
        });
    }
    let port_file = profile.join(ACTIVE_PORT_FILE);
    let read_port = || {
        fs::read_to_string(&port_file)
            .ok()
            .as_deref()
            .and_then(parse_active_port)
    };
    // Left behind by a browser that crashed or was killed.
    let _ = fs::remove_file(&port_file);

    let exe = resolve(exe)?;
    let mut child = Command::new(&exe)
        .args(launch_args(profile, url, headless))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;

    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut exited = None;
    let mut free_since: Option<Instant> = None;
    loop {
        if let Some((port, ws_path)) = read_port() {
            return Ok(Browser {
                port,
                ws_path,
                child: Some(child),
            });
        }
        if exited.is_none() {
            exited = child.try_wait().ok().flatten();
        }
        // The spawned process may only be a launcher: Chrome started with
        // administrator rights relaunches itself without them and exits, with
        // no documented exit code. Keep waiting while a browser holds the
        // profile; give up once none has for a while.
        if let Some(status) = exited {
            if profile_in_use(profile) {
                free_since = None;
            } else if free_since.get_or_insert_with(Instant::now).elapsed() >= RELAUNCH_GRACE {
                return Err(format!(
                    "{} exited ({status}) before DevTools came up",
                    exe.display()
                ));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err(format!(
                "{} did not open DevTools within {STARTUP_TIMEOUT:?}; if the kramer profile is open in another window (e.g. the sign-in window), close it and run kramer again",
                exe.display()
            ));
        }
        sleep(STARTUP_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_port_parsing() {
        assert_eq!(
            parse_active_port("51234\n/devtools/browser/0b1c-2d\n"),
            Some((51234, "/devtools/browser/0b1c-2d".to_owned()))
        );
        assert_eq!(
            parse_active_port("9222\r\n/devtools/browser/x\r\n"),
            Some((9222, "/devtools/browser/x".to_owned()))
        );
        // Partial write, garbage, port 0 and foreign paths are all "not yet".
        assert_eq!(parse_active_port("51234\n"), None);
        assert_eq!(parse_active_port(""), None);
        assert_eq!(parse_active_port("abc\n/devtools/browser/x"), None);
        assert_eq!(parse_active_port("0\n/devtools/browser/x"), None);
        assert_eq!(parse_active_port("9222\n/json/version"), None);
    }

    #[test]
    fn launch_args_isolate_profile_and_put_url_last() {
        let args = launch_args(Path::new("/p r/o"), "https://www.tiktok.com/", false);
        assert!(args.contains(&"--remote-debugging-port=0".to_owned()));
        assert!(args.contains(&"--disable-blink-features=AutomationControlled".to_owned()));
        assert!(args.contains(&"--user-data-dir=/p r/o".to_owned()));
        assert!(!args.iter().any(|a| a.starts_with("--headless")));
        assert_eq!(args.last().unwrap(), "https://www.tiktok.com/");
        let headless = launch_args(Path::new("/p"), "u", true);
        assert!(headless.contains(&"--headless=new".to_owned()));
        assert_eq!(headless.last().unwrap(), "u");
    }

    #[test]
    fn login_args_carry_no_automation_flags() {
        let urls = ["file:///p/kramer-sign-in.html".to_owned()];
        assert_eq!(
            login_args(Path::new("/p"), &urls),
            [
                "--user-data-dir=/p",
                "--no-first-run",
                "--no-default-browser-check",
                "file:///p/kramer-sign-in.html"
            ]
        );
    }

    #[test]
    fn file_urls() {
        assert_eq!(
            file_url(Path::new(r"C:\Users\a b\kramer\profile\x.html")),
            "file:///C:/Users/a%20b/kramer/profile/x.html"
        );
        assert_eq!(
            file_url(Path::new("/home/a#b/x.html")),
            "file:///home/a%23b/x.html"
        );
    }

    #[cfg(windows)]
    #[test]
    fn profile_lock_detection() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = env::temp_dir().join(format!("kramer-lock-detection-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(!profile_in_use(&dir), "no lockfile: free");
        // Exactly how Chrome holds it: open, no sharing.
        let held = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .share_mode(0)
            .open(dir.join("lockfile"))
            .unwrap();
        assert!(profile_in_use(&dir));
        drop(held);
        assert!(
            !profile_in_use(&dir),
            "stale lockfile of a dead browser: free"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sign_in_choice_round_trips() {
        let dir = env::temp_dir().join(format!("kramer-choice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(saved_sign_in_choice(&dir), None, "never asked");
        save_sign_in_choice(&dir, true).unwrap(); // also creates the dir
        assert_eq!(saved_sign_in_choice(&dir), Some(true));
        save_sign_in_choice(&dir, false).unwrap();
        assert_eq!(saved_sign_in_choice(&dir), Some(false));
        fs::write(dir.join(SIGN_IN_CHOICE_FILE), "garbage").unwrap();
        assert_eq!(
            saved_sign_in_choice(&dir),
            None,
            "unreadable answer: ask again"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_profile_is_namespaced() {
        let p = default_profile();
        assert!(p.ends_with(Path::new("kramer").join("profile")));
    }
}
