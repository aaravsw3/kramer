//! End-to-end: runs the real `kramer` binary against a local page that
//! reproduces TikTok's profile and video viewer (tests/fixture/tiktok.html),
//! in a headless browser. Skipped when no Chromium-based browser is installed.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const FIXTURE: &str = include_str!("fixture/tiktok.html");
/// Both runs end by establishing that nothing older loads, which takes
/// kramer's patience on purpose (MAX_LOAD_MISSES attempts of ~4 s).
const RUN_TIMEOUT: Duration = Duration::from_secs(240);
/// Slots per page of the history (TikTok: ~16-30).
const PAGE: usize = 4;
/// 2025-06-01 and 2024-12-01 (UTC): videos posted after / before the cutoff.
const RECENT: u64 = 1_748_736_000;
const OLD: u64 = 1_733_011_200;

#[derive(Clone)]
struct Item {
    /// TikTok-style: the top 32 bits are when the video was posted.
    id: String,
    reposted: bool,
    /// Listed although not reposted (TikTok's cached history).
    stale: bool,
    /// Swallows the first click on its repost button.
    flaky: bool,
    /// Shows another account's "reposted" label while not reposted by you.
    friend_tag: bool,
}

impl Item {
    /// Video `n`, posted `n` hours before `base`.
    fn new(n: u64, base: u64) -> Self {
        Self {
            id: (((base - n * 3_600) << 32) | n).to_string(),
            reposted: n != 5 && n != 6,
            stale: n == 5 || n == 6,
            flaky: n == 3,
            friend_tag: n == 6,
        }
    }
}

#[derive(Default)]
struct Server {
    items: Vec<Item>,
    /// The history, newest repost first: an item, or a slot whose repost was
    /// removed long ago (TikTok keeps paging over those, empty).
    slots: Vec<Option<usize>>,
    /// Repost requests per video, in order: "delete" / "publish".
    requests: HashMap<String, Vec<&'static str>>,
    decoy_clicks: u32,
    /// Full page loads of the fixture; kramer must never reload or navigate.
    page_loads: u32,
}

impl Server {
    /// One page of the history from `cursor`, like TikTok's
    /// /api/repost/item_list/: a removed repost's slot comes back empty.
    fn page_json(&self, cursor: usize) -> String {
        let end = (cursor + PAGE).min(self.slots.len());
        let listed: Vec<String> = self.slots[cursor.min(end)..end]
            .iter()
            .flatten()
            .map(|&i| &self.items[i])
            .filter(|i| i.reposted || i.stale)
            .map(|i| {
                format!(
                    r#"{{"id":"{}","reposted":{},"flaky":{},"friendTag":{}}}"#,
                    i.id, i.reposted, i.flaky, i.friend_tag
                )
            })
            .collect();
        format!(
            r#"{{"itemList":[{}],"hasMore":{},"cursor":{end}}}"#,
            listed.join(","),
            end < self.slots.len()
        )
    }
}

fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn handle(mut stream: TcpStream, state: &Mutex<Server>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; content_length];
    let _ = reader.read_exact(&mut body);

    let mut parts = request_line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut s = state.lock().unwrap();
    match (method, path) {
        ("GET", "/api/repost/item_list/") => {
            let cursor = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("cursor="))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            respond(
                &mut stream,
                "200 OK",
                "application/json",
                &s.page_json(cursor),
            )
        }
        ("POST", "/api/decoy") => {
            s.decoy_clicks += 1;
            respond(&mut stream, "200 OK", "application/json", "{}");
        }
        ("POST", "/tiktok/v1/upvote/delete" | "/tiktok/v1/upvote/publish") => {
            let kind = if path.ends_with("delete") {
                "delete"
            } else {
                "publish"
            };
            let id = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("item_id="))
                .unwrap_or("")
                .to_owned();
            if let Some(item) = s.items.iter_mut().find(|i| i.id == id) {
                item.reposted = kind == "publish";
                item.friend_tag = false;
            }
            s.requests.entry(id).or_default().push(kind);
            respond(
                &mut stream,
                "200 OK",
                "application/json",
                r#"{"status_code":0}"#,
            );
        }
        // Any document request counts, so a reload or a jump to any URL
        // (say /foryou) shows up, not just profile loads.
        ("GET", p) if !p.starts_with("/api/") && p != "/favicon.ico" => {
            s.page_loads += 1;
            if p.starts_with("/@") {
                respond(&mut stream, "200 OK", "text/html; charset=utf-8", FIXTURE)
            } else {
                respond(&mut stream, "404 Not Found", "text/plain", "not found")
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", "not found"),
    }
}

/// Which history the fixture serves and how far back kramer is told to go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// `--until 2025-04`. The history starts with empty slots (reposts removed
    /// before), so TikTok hides the Reposts tab; then 12 videos posted after
    /// April 2025 and 14 posted before it, which must all stay.
    BackToApril2025,
    /// No cutoff, Reposts tab showing: 14 videos, all of them go.
    Everything,
}

/// Serves the fixture, runs `kramer --headless --once` with `browser`, and
/// checks every repost in range was removed exactly once and nothing else
/// was touched.
fn sweep_with(browser: &Path, tag: &str, scenario: Scenario) {
    let mut items: Vec<Item> = (1..=14).map(|n| Item::new(n, RECENT)).collect();
    let mut slots: Vec<Option<usize>> = Vec::new();
    if scenario == Scenario::BackToApril2025 {
        items.truncate(12);
        // An old video reposted recently: listed among the recent ones, so
        // it goes, and does not count as where the history passes April.
        items[7] = Item::new(8, OLD);
        items.extend((13..=26).map(|n| Item::new(n, OLD)));
        slots.extend([None; 6]);
    }
    slots.extend((0..items.len()).map(Some));
    let state = Arc::new(Mutex::new(Server {
        items,
        slots,
        ..Server::default()
    }));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_state = Arc::clone(&state);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let st = Arc::clone(&server_state);
            thread::spawn(move || handle(stream, &st));
        }
    });

    let profile = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("kramer-e2e-{tag}"));
    let _ = std::fs::remove_dir_all(&profile);
    let url = format!("http://127.0.0.1:{port}/@tester");
    // The bare profile: kramer opens the Reposts tab itself (un-hiding it
    // when TikTok hid it) and loads the history.
    let mut args = vec!["--url", url.as_str(), "--headless", "--once"];
    if scenario == Scenario::BackToApril2025 {
        args.extend(["--until", "2025-04"]);
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_kramer"))
        .arg("--browser")
        .arg(browser)
        .arg("--profile")
        .arg(&profile)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > RUN_TIMEOUT {
            let _ = child.kill();
            panic!("kramer did not finish within {RUN_TIMEOUT:?}");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let requests = format!("{:?}", state.lock().unwrap().requests);
    let log = format!(
        "--- {tag} stdout ---\n{stdout}\n--- stderr ---\n{stderr}\n--- repost requests ---\n{requests}"
    );
    eprintln!("{log}"); // visible with --nocapture

    assert!(status.success(), "kramer exited with {status}\n{log}");
    let (removed, ending) = match scenario {
        Scenario::BackToApril2025 => (10, "back to 2025-04-01"),
        Scenario::Everything => (12, "TikTok has no older ones"),
    };
    assert!(
        stdout.contains(&format!("DONE · {removed} removed")),
        "summary missing\n{log}"
    );
    // The stale video and the other account's video.
    assert!(
        stdout.contains("2 not reposted"),
        "not-reposted videos not reported\n{log}"
    );
    assert!(
        stdout.contains(ending),
        "history not loaded to its end ({ending})\n{log}"
    );
    // The whole range is loaded before the viewer opens, so one pass removes
    // it; then one For You -> Profile hop for a fresh history that confirms
    // nothing is left. More hops: the viewer stopped short.
    let hops = stdout.matches("For You -> Profile").count();
    assert_eq!(
        hops, 1,
        "{hops} For You -> Profile hops: the viewer kept stopping short\n{log}"
    );
    let s = state.lock().unwrap();
    // The test's own first load; everything after it, including un-hiding
    // the Reposts tab and paging through the history, happens in-page.
    assert_eq!(
        s.page_loads, 1,
        "kramer reloaded the page or navigated by URL\n{log}"
    );
    for item in &s.items {
        let n = item.id.parse::<u64>().unwrap() & 0xffff_ffff;
        // Posted before the cutoff: past where the history passes it.
        let kept = scenario == Scenario::BackToApril2025 && n >= 13;
        let sent = s.requests.get(&item.id).cloned().unwrap_or_default();
        // Never a second delete (TikTok toggles); the other account's video
        // gets reposted by the click and kramer undoes that right away;
        // kept videos are never touched.
        let expected: &[&str] = match n {
            _ if kept => &[],
            5 => &[],
            6 => &["publish", "delete"],
            _ => &["delete"],
        };
        assert_eq!(
            sent, expected,
            "video {n}: unexpected repost requests\n{log}"
        );
        assert_eq!(
            item.reposted, kept,
            "video {n}: wrong repost state afterwards\n{log}"
        );
    }
    assert_eq!(
        s.decoy_clicks, 0,
        "clicked the photo-carousel chevron\n{log}"
    );
}

#[test]
fn removes_reposts_back_to_a_date_end_to_end() {
    let Some(browser) = kramer::browser::find_browser() else {
        eprintln!("skipping e2e: no Chrome, Brave or Edge installed");
        return;
    };
    sweep_with(&browser, "direct", Scenario::BackToApril2025);
}

/// Chrome started from an administrator terminal relaunches itself without
/// admin rights: the process kramer spawned exits at once (with no documented
/// exit code) while the real browser keeps starting. A launcher that detaches
/// the browser and exits with a failure code reproduces that.
#[cfg(windows)]
#[test]
fn survives_a_browser_that_relaunches_itself() {
    let Some(browser) = kramer::browser::find_browser() else {
        eprintln!("skipping e2e: no Chrome, Brave or Edge installed");
        return;
    };
    let launcher = Path::new(env!("CARGO_TARGET_TMPDIR")).join("relaunching-browser.cmd");
    std::fs::write(
        &launcher,
        format!("@start \"\" \"{}\" %*\r\n@exit /b 3\r\n", browser.display()),
    )
    .unwrap();
    sweep_with(&launcher, "relaunch", Scenario::Everything);
}
