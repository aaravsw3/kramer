//! The removal loop.
//!
//! WAITING  until the user is logged in; then open the profile and the
//!          Reposts tab automatically (or let the user do it)
//! ACTIVE   open the first (most recent) repost, then per video:
//!          wait until the side panel shows this video -> if "You reposted"
//!          is shown, click the repost control -> wait until the page
//!          registered the click -> click the down chevron -> repeat
//! VERIFY   TikTok's answer to each click (POST /upvote/delete for that
//!          item_id) is collected asynchronously, so the loop never waits for
//!          the network; only an accepted delete counts as removed
//! LOAD     before anything is removed, load the repost history into the grid:
//!          scroll so TikTok fetches page after page (watching its spinner
//!          and the pages it fetches), or, while the grid is still empty,
//!          switch Videos -> Reposts, which makes TikTok fetch the next page
//!          (its first pages come back empty once the newest reposts are
//!          removed). Stop where the history passes the `until` date, or
//!          where TikTok fetches nothing more
//! BATCH    then walk the viewer through everything loaded, top down
//! CYCLE    hop For You -> Profile for a fresh history from the top and go
//!          again, retrying failures, until the loaded history holds nothing
//!          new. TikTok hides the Reposts tab when its first page is empty;
//!          the tab still works, so kramer un-hides it and clicks it
//! COOLDOWN when TikTok refuses removals or pages, wait (1 min, doubling to
//!          10) and resume by itself: the run needs nobody at the keyboard
//! DONE     report; the on-page button restarts a run when clicked
//!
//! There are no fixed sleeps on the hot path: every wait resolves the instant
//! the DOM changes, and the timeouts below only bound failure cases.

use std::collections::{HashMap, HashSet};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cdp::{Cdp, Error, Result};

const PAGE_JS: &str = include_str!("page.js");
const WORLD: &str = "kramer";

/// Poll interval while waiting for the user (not on the hot path).
const IDLE_POLL: Duration = Duration::from_millis(120);
/// Poll interval while collecting TikTok's outstanding answers.
const VERDICT_POLL: Duration = Duration::from_millis(50);
/// How long TikTok may take to answer the last clicks of the run.
const VERDICT_WAIT: Duration = Duration::from_secs(8);

const OPEN_MS: u64 = 8_000; // grid click -> viewer shows that video
const PANEL_MS: u64 = 4_000; // viewer shows video -> its side panel is up
const ACK_MS: u64 = 1_500; // click -> page registered it (optimistic UI)
const NEXT_MS: u64 = 4_000; // chevron click -> URL shows the next video
const KEY_NEXT_MS: u64 = 2_500; // ArrowDown fallback -> next video
const PROBE_MS: u64 = 1_000; // synchronous probes
const LOAD_MORE_MS: u64 = 2_000; // loadMore(): scroll up, settle, scroll down
const GRID_MS: u64 = 5_000; // viewer closed -> profile back on screen
const ESCAPE_MS: u64 = 2_000; // same, after the Escape-key fallback
const NAV_MS: u64 = 5_000; // sidebar click -> the page it opens
/// Profile shown -> the Reposts tab shows up (TikTok adds it a moment late).
const TAB_WAIT: Duration = Duration::from_secs(6);
/// Between clicks on a Reposts tab that did not get selected.
const TAB_RECLICK: Duration = Duration::from_millis(1_500);
/// Poll interval while a page renders.
const LOAD_POLL: Duration = Duration::from_millis(100);
/// TikTok counts as stalled when it fetched nothing for this long on its own.
const AUTO_WAIT: Duration = Duration::from_secs(2);
/// A load attempt counts as a miss when, this long after it, neither new
/// videos nor a fetched page showed up and TikTok's spinner is not showing.
const LOAD_WAIT: Duration = Duration::from_secs(4);
/// ...or when the spinner has been showing this long.
const LOAD_MAX: Duration = Duration::from_secs(30);
/// Misses in a row before kramer concludes TikTok has no older reposts (it
/// fetches nothing once its history says there are no more). Measured on
/// the live site: a single attempt misses about one time in six.
const MAX_LOAD_MISSES: u32 = 8;
/// When the Reposts tab is missing from the profile altogether, hop For You
/// -> Profile and look again, staying on For You a bit longer each time.
const FOR_YOU_DWELL_MS: [u64; 10] = [
    1_500, 2_000, 2_500, 3_000, 4_000, 5_000, 6_000, 8_000, 10_000, 12_000,
];
/// Tries per video across sweeps before kramer gives up on it.
const MAX_ATTEMPTS: u8 = 3;
/// Sweeps in a row that may end stuck without handling anything new.
const MAX_STUCK_SWEEPS: u32 = 3;
/// First wait when TikTok refuses requests; doubles each time, up to the max.
const COOLDOWN_FIRST: Duration = Duration::from_secs(60);
const COOLDOWN_MAX: Duration = Duration::from_secs(600);

/// Consecutive failures that trigger a cooldown (TikTok is likely rate limiting).
const MAX_FAILS_IN_ROW: u32 = 5;
/// Consecutive videos without a "You reposted" tag, before anything was
/// clicked, after which kramer stops: the page layout no longer matches.
const MAX_UNRECOGNISED: u32 = 5;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub removed: u64,
    /// Opened but not your repost (stale grid entry, or another account's).
    pub skipped: u64,
    /// Still reposted after every attempt.
    pub failed: u64,
}

/// How a sweep ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// Nothing left to remove.
    Finished,
    /// Stopped early but worth retrying after reopening the profile; the
    /// reason is user-facing.
    Stuck(String),
    /// Stopped for good: the page no longer looks like TikTok's.
    Broken(String),
}

/// What getting the Reposts tab found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reposts {
    /// The Reposts tab is selected (its grid may still be empty: the history
    /// loads afterwards).
    Ready,
    /// The profile has no Reposts tab at all, not even a hidden one.
    Missing,
    /// The sidebar's For You / Profile entries are not on screen (or the
    /// video viewer still covers them), so kramer cannot hop.
    NoSidebar,
}

/// How one batch (what the viewer can walk without the grid loading more) ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Batch {
    /// Walked to the end of what is loaded.
    Done,
    /// The loaded history holds no video kramer has not handled.
    Empty,
    /// Worth another try after a fresh list; the reason is user-facing.
    Stuck(String),
    /// The page no longer looks like TikTok's.
    Broken(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// The page registered the click; TikTok's answer is collected later.
    /// `undo`: the video was not the user's repost, the first click reposted
    /// it and a second click took that back.
    Clicked {
        undo: bool,
    },
    NotReposted,
    Failed(String),
}

/// A click whose effect TikTok has not confirmed yet.
#[derive(Debug, Clone, Copy)]
struct Pending {
    started: Instant,
    /// Expecting the delete that undoes an accidental repost (not a removal).
    undo: bool,
}

/// TikTok's answer to one repost request, read from its reply body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Verdict {
    id: String,
    /// `delete` (un-reposted) or `publish` (reposted).
    kind: String,
    /// TikTok did it: the reply arrived and says `status_code: 0`. An HTTP
    /// 200 alone is not enough: refusals (rate limits, checks) come as 200
    /// with a non-zero status_code.
    ok: bool,
    /// Why not, for the log.
    why: String,
}

impl Verdict {
    /// From the request URL (`/upvote/<kind>?...item_id=<id>`) and its reply
    /// body (`None` when the request failed outright).
    fn parse(url: &str, body: Option<&str>) -> Option<Self> {
        let kind = ["delete", "publish"]
            .into_iter()
            .find(|k| url.contains(&format!("/upvote/{k}")))?;
        let query = url.split_once('?')?.1;
        let id = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("item_id="))?
            .to_owned();
        let (ok, why) = match body {
            None => (false, "the request failed".to_owned()),
            Some(body) => match serde_json::from_str::<Value>(body) {
                Ok(v) if v["status_code"] == 0 => (true, String::new()),
                Ok(v) => (
                    false,
                    format!(
                        "TikTok refused (status_code {}{})",
                        v["status_code"],
                        v["status_msg"]
                            .as_str()
                            .filter(|m| !m.is_empty())
                            .map(|m| format!(": {m}"))
                            .unwrap_or_default()
                    ),
                ),
                Err(_) => (false, "TikTok sent an unreadable reply".to_owned()),
            },
        };
        Some(Self {
            id,
            kind: kind.to_owned(),
            ok,
            why,
        })
    }

    fn removed(&self) -> bool {
        self.kind == "delete" && self.ok
    }
}

pub struct Remover<'a> {
    cdp: &'a mut Cdp,
    once: bool,
    /// Execution context of our isolated world; `None` after a reload.
    ctx: Option<i64>,
    /// Every video handled this run (whatever the outcome), so a run never
    /// opens a video twice: the grid keeps showing removed reposts.
    seen: HashSet<String>,
    /// With `until`: videos past the point where the history passes that
    /// date. Never opened.
    keep: HashSet<String>,
    /// Remove reposts back to this date (unix seconds) only; `None`: all.
    until: Option<i64>,
    /// Videos whose removal failed this run.
    failed: HashSet<String>,
    /// Clicked videos awaiting TikTok's answer.
    pending: HashMap<String, Pending>,
    /// Clicks sent this run (whatever TikTok answered).
    clicked: u64,
    stats: Stats,
    started: Instant,
    fails_in_row: u32,
    /// Removal attempts per video this run (failures are retried).
    attempts: HashMap<String, u8>,
    /// Next cooldown length.
    cooldown: Duration,
    unrecognised_in_row: u32,
    last_said: String,
}

impl<'a> Remover<'a> {
    pub fn new(cdp: &'a mut Cdp, once: bool, until: Option<i64>) -> Self {
        Self {
            cdp,
            once,
            ctx: None,
            seen: HashSet::new(),
            keep: HashSet::new(),
            until,
            failed: HashSet::new(),
            pending: HashMap::new(),
            clicked: 0,
            stats: Stats::default(),
            started: Instant::now(),
            fails_in_row: 0,
            attempts: HashMap::new(),
            cooldown: COOLDOWN_FIRST,
            unrecognised_in_row: 0,
            last_said: String::new(),
        }
    }

    pub fn stats(&self) -> Stats {
        Stats {
            failed: self.failed.len() as u64,
            ..self.stats
        }
    }

    /// Runs until the browser closes, or after one sweep with `once`.
    pub fn run(&mut self) -> Result<End> {
        loop {
            let profile = self.wait_for_reposts()?;
            self.stats = Stats::default();
            self.seen.clear();
            self.keep.clear();
            self.failed.clear();
            self.pending.clear();
            self.clicked = 0;
            self.fails_in_row = 0;
            self.attempts.clear();
            self.cooldown = COOLDOWN_FIRST;
            self.unrecognised_in_row = 0;
            self.started = Instant::now();
            self.say(&format!("ACTIVE: removing reposts from {profile}"));
            self.ui("active", "ACTIVE · starting…")?;

            let end = self.unattended()?;
            let summary = self.summary(&end);
            println!("kramer: {summary}");
            let kind = if matches!(end, End::Finished) && self.failed.is_empty() {
                "done"
            } else {
                "error"
            };
            if self.once {
                self.ui(kind, &summary)?;
                return Ok(end);
            }
            self.wait_for_click(kind, &format!("{summary} · click to run again"))?;
            self.last_said.clear();
        }
    }

    fn summary(&self, end: &End) -> String {
        let s = self.stats();
        let secs = self.started.elapsed().as_secs_f64();
        let mut text = format!(
            "DONE · {} removed in {:.1}s ({:.1}/s)",
            s.removed,
            secs,
            s.removed as f64 / secs.max(0.001)
        );
        if s.skipped > 0 {
            text += &format!(" · {} not reposted", s.skipped);
        }
        if s.failed > 0 {
            text += &format!(" · {} failed", s.failed);
        }
        if let End::Stuck(reason) | End::Broken(reason) = end {
            text += &format!(" · stopped: {reason}");
        }
        text
    }

    // ---- waiting for the user ------------------------------------------------

    /// Blocks until the tab shows the user's own Reposts grid; returns the
    /// profile URL. Once the user is logged in, kramer opens the profile and
    /// the Reposts tab by itself, through the sidebar.
    fn wait_for_reposts(&mut self) -> Result<String> {
        let mut auto_tried = false;
        loop {
            match self.js("state()", PROBE_MS) {
                Ok(s) if s["ready"] == true => {
                    return Ok(s["profile"].as_str().unwrap_or_default().to_owned());
                }
                Ok(s) => {
                    if let Some(me) = s["me"].as_str().filter(|_| !auto_tried).map(str::to_owned) {
                        auto_tried = true;
                        self.say(&format!("logged in; opening {me}"));
                        if self.ensure_reposts(false)? == Reposts::Ready {
                            return Ok(me);
                        }
                        continue;
                    }
                    let hint = s["say"]
                        .as_str()
                        .unwrap_or("Open your profile, then the Reposts tab");
                    let text = format!("KRAMER · {hint}");
                    self.ui("waiting", &text)?;
                    self.say(&format!("waiting: {hint}"));
                }
                Err(e) if e.is_transient() => {}
                Err(e) => return Err(e),
            }
            sleep(IDLE_POLL);
        }
    }

    fn wait_for_click(&mut self, kind: &str, text: &str) -> Result<()> {
        loop {
            if self.ui(kind, text)? > 0 {
                return Ok(());
            }
            sleep(IDLE_POLL);
        }
    }

    // ---- sweeping ---------------------------------------------------------------

    /// Removes the reposts, unattended, in one continuous in-page flow: load
    /// the history (back to `until`, or all of it), walk the viewer through
    /// it, close it, hop For You -> Profile for a fresh history from the top
    /// and go again, until the loaded history holds nothing new. Nothing is
    /// ever reloaded or opened by URL.
    fn unattended(&mut self) -> Result<End> {
        let end = self.batches()?;
        self.settle()?;
        Ok(end)
    }

    fn batches(&mut self) -> Result<End> {
        let mut idle_batches = 0;
        loop {
            let seen_before = self.seen.len();
            let batch = self.sweep_batch()?;
            let worked = self.seen.len() > seen_before;
            match &batch {
                Batch::Broken(reason) => return Ok(End::Broken(reason.clone())),
                Batch::Empty => return Ok(End::Finished),
                Batch::Stuck(reason) => self.say(&format!("{reason}; recovering")),
                Batch::Done => {}
            }
            idle_batches = if worked { 0 } else { idle_batches + 1 };
            if idle_batches > MAX_STUCK_SWEEPS {
                let reason = match batch {
                    Batch::Stuck(reason) => reason,
                    _ => "no progress".to_owned(),
                };
                return Ok(End::Stuck(reason));
            }
            // Every answer is in before the page moves on.
            self.settle()?;
            // A viewer that did not close covers the sidebar; the hop below
            // then finds no entries and says so.
            let closed = self.close_viewer()?;
            match self.ensure_reposts(true)? {
                Reposts::Ready => {}
                Reposts::Missing => {
                    return Ok(End::Stuck(format!(
                        "the profile showed no Reposts tab after {} For You -> Profile hops",
                        FOR_YOU_DWELL_MS.len()
                    )));
                }
                Reposts::NoSidebar if !closed => {
                    return Ok(End::Stuck("could not close the video viewer".into()));
                }
                Reposts::NoSidebar => {
                    return Ok(End::Stuck(
                        "could not find For You / Profile in TikTok's sidebar".into(),
                    ));
                }
            }
            // Failed videos get another try, up to MAX_ATTEMPTS each.
            let (failed, attempts) = (&self.failed, &self.attempts);
            self.seen.retain(|id| {
                !failed.contains(id) || attempts.get(id).copied().unwrap_or(0) >= MAX_ATTEMPTS
            });
        }
    }

    /// One batch: load the history, open the first video not handled yet
    /// and walk the viewer to the end of what is loaded.
    fn sweep_batch(&mut self) -> Result<Batch> {
        self.load_history()?;
        let skip: Vec<&String> = self.seen.iter().chain(&self.keep).collect();
        let target = self.js(&format!("firstPending({})", json!(skip)), PROBE_MS)?;
        match target["state"].as_str() {
            Some("found") => {}
            Some("covered") => {
                return Ok(Batch::Stuck(
                    "the next video in the grid is covered by a popup".into(),
                ));
            }
            _ => return Ok(Batch::Empty),
        }
        let id = target["id"].as_str().unwrap_or_default().to_owned();
        self.click(&target)?;
        if self.js(&format!("awaitItem({}, {OPEN_MS})", json!(id)), OPEN_MS)? != true {
            return Ok(Batch::Stuck("the video viewer did not open".into()));
        }
        Ok(match self.chain(id)? {
            Some(reason) => Batch::Broken(reason),
            None => Batch::Done,
        })
    }

    // ---- loading the history -------------------------------------------------------

    /// Loads the repost history into the grid before anything is removed,
    /// back to `until` or, without it, until TikTok fetches nothing more.
    /// While the grid is empty (TikTok's first pages are empty once the
    /// newest reposts are gone) each Videos -> Reposts switch makes TikTok
    /// fetch the next page; once videos show, scrolling does. Every attempt
    /// waits on what the page shows (new videos, a fetched page, the
    /// spinner); only MAX_LOAD_MISSES attempts in a row that fetch nothing
    /// mean the history has no more. Not capped otherwise.
    fn load_history(&mut self) -> Result<()> {
        let until = json!(self.until);
        let mut misses = 0;
        loop {
            let f = self.js(&format!("feed({until})"), PROBE_MS)?;
            let tiles = f["tiles"].as_u64().unwrap_or(0);
            if f["boundary"].as_i64().unwrap_or(-1) >= 0 {
                if let Some(keep) = f["keep"].as_array() {
                    self.keep
                        .extend(keep.iter().filter_map(Value::as_str).map(str::to_owned));
                }
                self.say(&format!(
                    "loaded {tiles} reposts, back to {}",
                    self.until.map(crate::cli::day).unwrap_or_default()
                ));
                return Ok(());
            }
            if misses >= MAX_LOAD_MISSES {
                self.say(&format!("loaded {tiles} reposts: TikTok has no older ones"));
                return Ok(());
            }
            let text = format!("LOADING · {tiles} reposts loaded · click to pause");
            if self.ui("active", &text)? > 0 {
                self.pause("PAUSED · click to resume")?;
            }
            let pages = f["pages"].as_u64().unwrap_or(0);
            // With the Reposts tab open TikTok pages through the history by
            // itself, ~3 pages a second through empty stretches (measured
            // live). Switching tabs then only interrupts it, so first just
            // wait; nudge only once it has stalled.
            if self.await_load(tiles, pages, AUTO_WAIT)? {
                misses = 0;
                continue;
            }
            if tiles == 0 {
                self.next_page_by_tab()?;
            } else {
                self.js_or_null("loadMore()", LOAD_MORE_MS)?;
            }
            misses = if self.await_load(tiles, pages, LOAD_WAIT)? {
                0
            } else {
                misses + 1
            };
        }
    }

    /// `true` once new videos or a newly fetched page show up; `false` when
    /// neither does within `wait` while no spinner shows, or within LOAD_MAX
    /// in any case.
    fn await_load(&mut self, tiles: u64, pages: u64, wait: Duration) -> Result<bool> {
        let start = Instant::now();
        loop {
            sleep(LOAD_POLL);
            let f = self.js_or_null("feed(null)", PROBE_MS)?;
            if f.is_null() {
                continue;
            }
            if f["tiles"].as_u64().unwrap_or(0) > tiles || f["pages"].as_u64().unwrap_or(0) > pages
            {
                return Ok(true);
            }
            let elapsed = start.elapsed();
            if elapsed > LOAD_MAX || (elapsed > wait && f["loading"] != true) {
                return Ok(false);
            }
        }
    }

    /// With nothing in the grid, TikTok's scroll loader has nothing to hang
    /// on, but every click on the Reposts tab makes it fetch the next page
    /// (measured on the live site), so: Videos, then Reposts.
    fn next_page_by_tab(&mut self) -> Result<()> {
        let at = self.js_or_null("videosTabPoint()", PROBE_MS)?;
        if !at.is_null() {
            self.click(&at)?;
        }
        // Wait for the switch to land before clicking back.
        let start = Instant::now();
        while start.elapsed() < TAB_WAIT {
            let s = self.js_or_null("state()", PROBE_MS)?;
            if s["tab"] != "selected" && !s.is_null() {
                break;
            }
            sleep(LOAD_POLL);
        }
        if self.select_reposts()? == Reposts::Missing {
            self.say("the Reposts tab disappeared while loading");
        }
        Ok(())
    }

    /// Gets the Reposts tab selected, the way TikTok allows it: if the
    /// profile already has it (and no `fresh` history is needed), just click
    /// it; otherwise hop For You -> Profile in the sidebar first. TikTok
    /// hides the tab whenever its first page of history comes back empty;
    /// the tab still works, so kramer un-hides it. Only clicks; never
    /// reloads or opens a URL.
    fn ensure_reposts(&mut self, fresh: bool) -> Result<Reposts> {
        if !fresh {
            let s = self.js_or_null("state()", PROBE_MS)?;
            if s["ready"] == true {
                return Ok(Reposts::Ready);
            }
            // On the profile (state reports a tab, even a missing one): give
            // TikTok its moment to render the tab before hopping anywhere.
            if s["tab"].is_string() {
                let found = self.select_reposts()?;
                if found != Reposts::Missing {
                    return Ok(found);
                }
            }
        }
        for (attempt, &dwell) in FOR_YOU_DWELL_MS.iter().enumerate() {
            // An event, not a status: printed every time (say() drops repeats).
            println!(
                "kramer: getting the Reposts tab: For You -> Profile ({}/{})",
                attempt + 1,
                FOR_YOU_DWELL_MS.len()
            );
            if !self.hop_for_you(Duration::from_millis(dwell))? {
                return Ok(Reposts::NoSidebar);
            }
            let found = self.select_reposts()?;
            if found != Reposts::Missing {
                return Ok(found);
            }
        }
        Ok(Reposts::Missing)
    }

    /// Clicks For You in the sidebar, stays `dwell`, clicks Profile. `false`
    /// when the sidebar entries cannot be found.
    fn hop_for_you(&mut self, dwell: Duration) -> Result<bool> {
        let Some(at) = self.nav_point("foryou")? else {
            return Ok(false);
        };
        self.click(&at)?;
        self.js_or_null(&format!("awaitOffProfile({NAV_MS})"), NAV_MS)?;
        let end = Instant::now() + dwell;
        while Instant::now() < end {
            self.ui(
                "active",
                "ACTIVE · getting a fresh Reposts list: For You -> Profile",
            )?;
            sleep(LOAD_POLL);
        }
        let Some(at) = self.nav_point("profile")? else {
            return Ok(false);
        };
        self.click(&at)?;
        self.js_or_null(&format!("awaitProfile({NAV_MS})"), NAV_MS)?;
        Ok(true)
    }

    fn nav_point(&mut self, kind: &str) -> Result<Option<Value>> {
        let at = self.js_or_null(&format!("navPoint({})", json!(kind)), PROBE_MS)?;
        Ok((!at.is_null()).then_some(at))
    }

    /// Selects the Reposts tab of the profile now showing, un-hiding it if
    /// TikTok hid it. `Missing` when the profile has no such tab.
    fn select_reposts(&mut self) -> Result<Reposts> {
        let start = Instant::now();
        let mut clicked: Option<Instant> = None;
        loop {
            let elapsed = start.elapsed();
            match self.js("state()", PROBE_MS) {
                Ok(s) if s["ready"] == true || s["tab"] == "selected" => {
                    return Ok(Reposts::Ready);
                }
                Ok(s) => match s["tab"].as_str() {
                    Some("hidden") => {
                        self.js_or_null("revealTab()", PROBE_MS)?;
                    }
                    Some("unselected") => {
                        if clicked.is_none_or(|t| t.elapsed() > TAB_RECLICK) {
                            let at = self.js_or_null("tabPoint()", PROBE_MS)?;
                            if !at.is_null() {
                                self.click(&at)?;
                                clicked = Some(Instant::now());
                            }
                        }
                    }
                    _ if elapsed > TAB_WAIT => return Ok(Reposts::Missing),
                    _ => {}
                },
                Err(e) if e.is_transient() => {}
                Err(e) => return Err(e),
            }
            if elapsed > TAB_WAIT * 2 {
                return Ok(Reposts::Missing);
            }
            sleep(LOAD_POLL);
        }
    }

    /// Waits out TikTok refusing requests, longer each time (reset by a
    /// confirmed removal). Clicking the status button resumes at once.
    fn cool_down(&mut self, reason: &str) -> Result<()> {
        let wait = self.cooldown;
        self.cooldown = (wait * 2).min(COOLDOWN_MAX);
        println!("kramer: {reason}; resuming in {}s", wait.as_secs());
        let end = Instant::now() + wait;
        while Instant::now() < end {
            let left = end.saturating_duration_since(Instant::now()).as_secs() + 1;
            let text = format!("COOLDOWN · {reason} · resuming in {left}s · click to resume now");
            if self.ui("paused", &text)? > 0 {
                break;
            }
            sleep(IDLE_POLL);
        }
        println!("kramer: resumed");
        Ok(())
    }

    /// Processes the open video and every video after it in the viewer, up
    /// to the end of the loaded batch. Returns a reason when the run must stop.
    fn chain(&mut self, mut id: String) -> Result<Option<String>> {
        loop {
            self.seen.insert(id.clone());
            *self.attempts.entry(id.clone()).or_default() += 1;
            let t0 = Instant::now();
            let outcome = self.remove(&id)?;
            self.record(&id, outcome, t0);
            if self.unrecognised_in_row >= MAX_UNRECOGNISED && self.clicked == 0 {
                return Ok(Some(format!(
                    "no \"You reposted\" tag on {MAX_UNRECOGNISED} videos in a row; TikTok's layout may have changed"
                )));
            }
            self.collect()?;
            if self.fails_in_row >= MAX_FAILS_IN_ROW {
                self.fails_in_row = 0;
                self.cool_down(&format!(
                    "{MAX_FAILS_IN_ROW} failures in a row (rate limited?)"
                ))?;
            }
            let rate = self.stats.removed as f64 / self.started.elapsed().as_secs_f64().max(0.001);
            let text = format!(
                "ACTIVE · {} removed · {rate:.1}/s · click to pause",
                self.stats.removed
            );
            if self.ui("active", &text)? > 0 {
                self.pause("PAUSED · click to resume")?;
            }
            match self.advance(&id)? {
                Some(next) if !self.seen.contains(&next) && !self.keep.contains(&next) => id = next,
                // End of what is loaded, the viewer looped back, or the
                // history passed `until`.
                _ => return Ok(None),
            }
        }
    }

    /// Closes the video viewer and waits for the profile: its close button,
    /// else the Escape key. Never the browser's back button or a reload:
    /// the run stays in one in-page flow.
    fn close_viewer(&mut self) -> Result<bool> {
        let at = self.js("closePoint()", PROBE_MS)?;
        if !at.is_null() {
            self.click(&at)?;
            if self.js(&format!("awaitProfile({GRID_MS})"), GRID_MS)? == true {
                return Ok(true);
            }
        }
        self.key("Escape", 27)?;
        Ok(self.js(&format!("awaitProfile({ESCAPE_MS})"), ESCAPE_MS)? == true)
    }

    /// Clicks "remove repost" on the video the viewer is showing, if it is
    /// reposted, and waits only until the page registered the click.
    fn remove(&mut self, id: &str) -> Result<Outcome> {
        let id_js = json!(id);
        let mut button = self.js(&format!("awaitRepost({id_js}, {PANEL_MS})"), PANEL_MS)?;
        for _ in 0..2 {
            match button["state"].as_str() {
                Some("reposted") => {}
                Some("none") => return Ok(Outcome::NotReposted),
                other => {
                    return Ok(Outcome::Failed(format!(
                        "repost button {}",
                        other.unwrap_or("unknown")
                    )));
                }
            }
            self.click(&button)?;
            match self
                .js(&format!("awaitAck({id_js}, {ACK_MS})"), ACK_MS)?
                .as_str()
            {
                Some("sent" | "ack") => return Ok(Outcome::Clicked { undo: false }),
                Some("published") => return self.undo_repost(id),
                Some("moved") => return Ok(Outcome::Failed("viewer left the video".into())),
                // Nothing toggled and nothing was sent: the click was
                // swallowed, so clicking again cannot re-repost. Re-read the
                // state first in case the page caught up meanwhile.
                _ => {
                    button = self.js(&format!("awaitRepost({id_js}, 0)"), PROBE_MS)?;
                    if button["state"] == "none" {
                        return Ok(Outcome::Clicked { undo: false });
                    }
                }
            }
        }
        Ok(Outcome::Failed("the page ignored the click".into()))
    }

    /// The "reposted" label belonged to another account, so the click just
    /// reposted the video (TikTok answered `publish`). Click once more to
    /// take that back.
    fn undo_repost(&mut self, id: &str) -> Result<Outcome> {
        let id_js = json!(id);
        let failed = || {
            Outcome::Failed("was not your repost; kramer's click reposted it and undoing failed: remove it by hand".into())
        };
        // The publish answer is in; drop it so the next acknowledgement is
        // the undo's own.
        self.js(&format!("forget({id_js})"), PROBE_MS)?;
        let button = self.js(&format!("awaitRepost({id_js}, {PANEL_MS})"), PANEL_MS)?;
        if button["state"] != "reposted" {
            return Ok(failed());
        }
        self.click(&button)?;
        Ok(
            match self
                .js(&format!("awaitAck({id_js}, {ACK_MS})"), ACK_MS)?
                .as_str()
            {
                Some("sent" | "ack") => Outcome::Clicked { undo: true },
                _ => failed(),
            },
        )
    }

    fn record(&mut self, id: &str, outcome: Outcome, started: Instant) {
        match outcome {
            Outcome::Clicked { undo } => {
                self.clicked += 1;
                self.unrecognised_in_row = 0;
                self.pending
                    .insert(id.to_owned(), Pending { started, undo });
            }
            Outcome::NotReposted => {
                self.stats.skipped += 1;
                self.failed.remove(id);
                self.unrecognised_in_row += 1;
                println!("  skipped  {id}  not reposted");
            }
            Outcome::Failed(why) => {
                self.failed.insert(id.to_owned());
                self.fails_in_row += 1;
                println!("  FAILED   {id}  {why}");
            }
        }
    }

    /// Applies TikTok's answers that arrived since the last call.
    fn collect(&mut self) -> Result<()> {
        // The page's copy of the answers only serves awaitAck; clear it so a
        // retried video's old answer cannot pass for its new one.
        self.js_or_null("drain()", PROBE_MS)?;
        let mut answers = Vec::new();
        for request in self.cdp.take_requests()? {
            let body = if request.ok {
                match self.cdp.response_body(&request.id) {
                    Ok(body) => Some(body),
                    Err(e @ (Error::Closed | Error::TabClosed)) => return Err(e),
                    // Evicted from Chrome's buffer: unknown, so not counted
                    // as removed; the video gets retried.
                    Err(_) => Some(String::new()),
                }
            } else {
                None
            };
            answers.extend(Verdict::parse(&request.url, body.as_deref()));
        }
        for verdict in answers {
            let Some(pending) = self.pending.get(&verdict.id).copied() else {
                // Requests for videos kramer did not click (the user's own).
                continue;
            };
            if pending.undo && verdict.kind == "publish" {
                continue; // the accidental repost itself; the undo's delete follows
            }
            self.pending.remove(&verdict.id);
            let id = verdict.id.as_str();
            match (verdict.removed(), pending.undo) {
                (true, false) => {
                    self.stats.removed += 1;
                    self.failed.remove(id);
                    self.fails_in_row = 0;
                    self.cooldown = COOLDOWN_FIRST;
                    println!(
                        "  removed  {id}  #{} {} ms",
                        self.stats.removed,
                        pending.started.elapsed().as_millis()
                    );
                }
                (true, true) => {
                    self.stats.skipped += 1;
                    self.failed.remove(id);
                    println!(
                        "  skipped  {id}  another account's repost (kramer's accidental repost was undone)"
                    );
                }
                (false, _) => {
                    self.failed.insert(verdict.id.clone());
                    self.fails_in_row += 1;
                    if verdict.kind == "publish" {
                        println!(
                            "  FAILED   {id}  kramer's click reposted it (another account's label): remove it by hand"
                        );
                    } else {
                        println!("  FAILED   {id}  {}", verdict.why);
                    }
                }
            }
        }
        Ok(())
    }

    /// Waits for TikTok's answers to every outstanding click before the run
    /// is reported.
    fn settle(&mut self) -> Result<()> {
        let deadline = Instant::now() + VERDICT_WAIT;
        while !self.pending.is_empty() && Instant::now() < deadline {
            sleep(VERDICT_POLL);
            self.collect()?;
        }
        for (id, _) in self.pending.drain() {
            println!("  FAILED   {id}  no answer from TikTok");
            self.failed.insert(id);
        }
        Ok(())
    }

    /// Moves the viewer to the next video; `None` at the end of the list.
    fn advance(&mut self, id: &str) -> Result<Option<String>> {
        let id_js = json!(id);
        let next = self.js("nextPoint()", PROBE_MS)?;
        match next["state"].as_str() {
            Some("end") => return Ok(None),
            Some("next") => {
                self.click(&next)?;
                if let Some(n) = self
                    .js(&format!("awaitIdChange({id_js}, {NEXT_MS})"), NEXT_MS)?
                    .as_str()
                {
                    return Ok(Some(n.to_owned()));
                }
            }
            _ => {}
        }
        // No recognisable chevron (or it did nothing): TikTok's own shortcut.
        self.key("ArrowDown", 40)?;
        Ok(self
            .js(
                &format!("awaitIdChange({id_js}, {KEY_NEXT_MS})"),
                KEY_NEXT_MS,
            )?
            .as_str()
            .map(str::to_owned))
    }

    fn pause(&mut self, text: &str) -> Result<()> {
        println!("kramer: {text}");
        self.wait_for_click("paused", text)?;
        println!("kramer: resumed");
        Ok(())
    }

    // ---- page plumbing -----------------------------------------------------------

    /// Calls `__kramer.<call>` in the isolated world, (re)installing it after
    /// navigations.
    fn js(&mut self, call: &str, budget_ms: u64) -> Result<Value> {
        let expression = format!("__kramer.{call}");
        let mut retried = false;
        loop {
            let ctx = match self.ctx {
                Some(ctx) => ctx,
                None => self.install()?,
            };
            match self
                .cdp
                .evaluate(ctx, &expression, Duration::from_millis(budget_ms))
            {
                Err(e) if e.is_context_loss() && !retried => {
                    self.ctx = None;
                    retried = true;
                }
                other => return other,
            }
        }
    }

    /// `js`, with a transient failure (page mid-render) read as `null`.
    fn js_or_null(&mut self, call: &str, budget_ms: u64) -> Result<Value> {
        match self.js(call, budget_ms) {
            Err(e) if e.is_transient() => Ok(Value::Null),
            other => other,
        }
    }

    fn install(&mut self) -> Result<i64> {
        let tree = self.cdp.call("Page.getFrameTree", json!({}))?;
        let frame = tree["frameTree"]["frame"]["id"]
            .as_str()
            .ok_or_else(|| Error::Protocol("no main frame".into()))?
            .to_owned();
        let world = self.cdp.call(
            "Page.createIsolatedWorld",
            json!({ "frameId": frame, "worldName": WORLD }),
        )?;
        let ctx = world["executionContextId"]
            .as_i64()
            .ok_or_else(|| Error::Protocol("createIsolatedWorld returned no context".into()))?;
        self.cdp
            .evaluate(ctx, PAGE_JS, Duration::from_millis(PROBE_MS))?;
        self.ctx = Some(ctx);
        Ok(ctx)
    }

    /// Updates the on-page status button; returns clicks since the last call.
    /// A navigation in flight just skips one update; a closed browser is fatal.
    fn ui(&mut self, kind: &str, text: &str) -> Result<u64> {
        match self.js(&format!("ui({}, {})", json!(kind), json!(text)), PROBE_MS) {
            Ok(v) => Ok(v.as_u64().unwrap_or(0)),
            Err(e) if e.is_transient() => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn say(&mut self, line: &str) {
        if line != self.last_said {
            println!("kramer: {line}");
            self.last_said = line.to_owned();
        }
    }

    /// Trusted left click at the `{x, y}` viewport point returned by page.js.
    fn click(&mut self, at: &Value) -> Result<()> {
        let (x, y) = (
            at["x"].as_f64().unwrap_or_default(),
            at["y"].as_f64().unwrap_or_default(),
        );
        let event = |kind: &str, buttons: u8| json!({ "type": kind, "x": x, "y": y, "button": "left", "buttons": buttons, "clickCount": 1 });
        self.cdp.call_batch(&[
            (
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y }),
            ),
            ("Input.dispatchMouseEvent", event("mousePressed", 1)),
            ("Input.dispatchMouseEvent", event("mouseReleased", 0)),
        ])
    }

    /// Trusted key press (`key` doubles as the DOM `code`; true for the
    /// arrow and Escape keys used here).
    fn key(&mut self, key: &str, virtual_key: u32) -> Result<()> {
        let event = |kind: &str| json!({ "type": kind, "key": key, "code": key, "windowsVirtualKeyCode": virtual_key, "nativeVirtualKeyCode": virtual_key });
        self.cdp.call_batch(&[
            ("Input.dispatchKeyEvent", event("rawKeyDown")),
            ("Input.dispatchKeyEvent", event("keyUp")),
        ])
    }
}
#[cfg(test)]
mod tests {
    use super::Verdict;

    const DELETE: &str =
        "https://www.tiktok.com/tiktok/v1/upvote/delete?aid=1988&item_id=7715447468002954535";

    #[test]
    fn verdict_needs_status_code_zero() {
        // Measured live: TikTok's reply to a removal it did.
        let done = r#"{"delete_result":{"delete_video_status":1},"status_code":0,"status_msg":""}"#;
        let v = Verdict::parse(DELETE, Some(done)).unwrap();
        assert_eq!(
            (v.id.as_str(), v.kind.as_str()),
            ("7715447468002954535", "delete")
        );
        assert!(v.removed());

        // HTTP 200 with a refusal inside: not removed.
        let refused = Verdict::parse(
            DELETE,
            Some(r#"{"status_code":2053,"status_msg":"Too many requests"}"#),
        )
        .unwrap();
        assert!(!refused.removed());
        assert!(refused.why.contains("2053") && refused.why.contains("Too many requests"));

        for body in [
            None,
            Some(""),
            Some("<html>"),
            Some(r#"{"status_msg":"x"}"#),
        ] {
            assert!(!Verdict::parse(DELETE, body).unwrap().removed(), "{body:?}");
        }
    }

    #[test]
    fn verdict_kind_and_id_from_url() {
        let publish = "https://www.tiktok.com/tiktok/v1/upvote/publish?item_id=42&aid=1988";
        let v = Verdict::parse(publish, Some(r#"{"status_code":0}"#)).unwrap();
        assert_eq!(
            (v.id.as_str(), v.kind.as_str(), v.ok),
            ("42", "publish", true)
        );
        assert!(!v.removed());
        assert!(Verdict::parse("https://www.tiktok.com/tiktok/v1/upvote/delete", None).is_none());
        assert!(
            Verdict::parse(
                "https://www.tiktok.com/api/repost/item_list/?cursor=0",
                None
            )
            .is_none()
        );
    }
}
