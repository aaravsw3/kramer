use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

use kramer::browser;
use kramer::cdp::{Cdp, Error};
use kramer::cli::{self, Args};
use kramer::remover::{End, Remover};

fn main() -> ExitCode {
    let args = match cli::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("kramer: {e}");
            return finish(ExitCode::from(64));
        }
    };
    if args.help {
        print!("{}", cli::USAGE);
        return finish(ExitCode::SUCCESS);
    }
    finish(match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("kramer: {e}");
            ExitCode::FAILURE
        }
    })
}

/// Started by double-clicking `kramer.exe`, the console window belongs to
/// kramer alone and Windows closes it the instant kramer exits, taking the
/// final summary or error with it. Wait for Enter first in that case.
fn finish(code: ExitCode) -> ExitCode {
    if owns_console() && io::stdin().is_terminal() {
        print!("kramer: press Enter to close this window");
        let _ = io::stdout().flush();
        let _ = io::stdin().lock().read_line(&mut String::new());
    }
    code
}

/// True when no other process (a shell) shares this console.
#[cfg(windows)]
fn owns_console() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
    }
    let mut pids = [0u32; 2];
    // SAFETY: the buffer is valid for `pids.len()` entries; the call writes
    // at most that many and returns the total number of attached processes.
    unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) == 1 }
}

#[cfg(not(windows))]
fn owns_console() -> bool {
    false
}

fn run(args: &Args) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let profile = args
        .profile
        .clone()
        .unwrap_or_else(browser::default_profile);
    if wants_google_sign_in(args, &profile)? {
        sign_in(args, &profile)?;
    }
    let until = how_far_back(args)?;
    if browser::running(&profile).is_none() && browser::profile_in_use(&profile) {
        // A normal (uncontrolled) window, e.g. the sign-in window, still has
        // the profile; launching now would just open a tab in it.
        println!(
            "kramer: kramer's profile is open in a normal browser window: close that window to continue"
        );
        browser::wait_until_released(&profile);
    }
    let mut browser = browser::start(args.browser.as_deref(), &profile, &args.url, args.headless)?;
    let launched = browser.child.is_some();
    println!(
        "kramer: {} browser (profile {})",
        if launched {
            "launched"
        } else {
            "re-attached to running"
        },
        profile.display()
    );

    let mut cdp = Cdp::connect(browser.port, &browser.ws_path)?;
    attach(&mut cdp, &args.url, launched)?;
    println!(
        "kramer: once you are logged in, kramer opens your profile and Reposts tab by itself and keeps going until {}",
        match until {
            Some(t) => format!("every repost back to {} is gone", cli::day(t)),
            None => "every repost is gone".to_owned(),
        }
    );
    println!(
        "kramer: (logged out? Google sign-in is blocked in this window: close it and run `kramer --login`)"
    );

    let mut remover = Remover::new(&mut cdp, args.once, until);
    let code = match remover.run() {
        Ok(End::Finished) if remover.stats().failed == 0 => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(2),
        Err(e @ (Error::Closed | Error::TabClosed)) => {
            let s = remover.stats();
            println!("kramer: {e} · {} removed · {} failed", s.removed, s.failed);
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => return Err(e.into()),
    };

    if args.once
        && let Some(mut child) = browser.child.take()
    {
        // Closing via DevTools lets Chrome flush the profile (and your login).
        if cdp.browser_call("Browser.close", json!({})).is_err() {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    Ok(code)
}

/// How far back to remove reposts: `--until`, else asked at the terminal
/// (Enter: all of them). Without a terminal (automation), all of them.
fn how_far_back(args: &Args) -> io::Result<Option<i64>> {
    if args.until.is_some() || args.headless || !io::stdin().is_terminal() {
        return Ok(args.until);
    }
    loop {
        print!(
            "kramer: remove reposts back to which month? (e.g. 2025-04; older ones stay. Enter: all of them) "
        );
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().lock().read_line(&mut answer)?;
        if answer.trim().is_empty() {
            return Ok(None);
        }
        match cli::parse_date(&answer) {
            Ok(t) => return Ok(Some(t)),
            Err(e) => println!("kramer: {e}"),
        }
    }
}

/// Whether to open the sign-in window first. Asked once per profile; the
/// answer is remembered, and from then on kramer opens straight into the
/// login saved in the profile. `--login` always signs in (expired session,
/// other account). A "yes" is only saved once the sign-in step finished (see
/// `sign_in`), so a failed or aborted sign-in is offered again next run.
fn wants_google_sign_in(args: &Args, profile: &Path) -> io::Result<bool> {
    if args.login {
        return Ok(true);
    }
    if browser::saved_sign_in_choice(profile).is_some() {
        println!("kramer: using your saved TikTok login (run `kramer --login` to sign in again)");
        return Ok(false);
    }
    if args.headless || !io::stdin().is_terminal() {
        return Ok(false);
    }
    print!("kramer: does your TikTok account sign in with Google? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    let google = cli::is_yes(&answer);
    if !google {
        browser::save_sign_in_choice(profile, false)?;
    }
    Ok(google)
}

/// Lets the user sign in inside an ordinary (uncontrolled) browser window on
/// kramer's profile, where Google sign-in works, before the controlled
/// browser starts on the same, now logged-in, profile.
fn sign_in(args: &Args, profile: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if let Some((port, ws_path)) = browser::running(profile) {
        // kramer's own controlled window still has the profile; Google would
        // keep refusing there, so close it first.
        println!("kramer: closing kramer's controlled browser window to sign in");
        let mut cdp = Cdp::connect(port, &ws_path)?;
        let _ = cdp.browser_call("Browser.close", json!({}));
    }
    println!(
        "kramer: STEP 1  a sign-in window opens. Sign in to TikTok there (\"Continue with Google\" works)."
    );
    println!("kramer:         nothing gets removed in that window: kramer does not control it.");
    println!("kramer: STEP 2  when signed in, CLOSE that whole window (macOS: Cmd+Q).");
    println!(
        "kramer: STEP 3  kramer then opens its own window, already logged in, with the green button."
    );
    browser::login(args.browser.as_deref(), profile)?;
    browser::save_sign_in_choice(profile, true)?;
    println!("kramer: sign-in window closed; opening kramer's window");
    Ok(())
}

/// Attaches to the TikTok tab (opening one if needed) with a flattened session.
fn attach(cdp: &mut Cdp, url: &str, launched: bool) -> Result<(), Error> {
    let targets = cdp.browser_call("Target.getTargets", json!({}))?;
    let pages: Vec<&Value> = targets["targetInfos"]
        .as_array()
        .map(|t| t.iter().filter(|t| t["type"] == "page").collect())
        .unwrap_or_default();
    let tiktok = pages
        .iter()
        .find(|t| t["url"].as_str().is_some_and(|u| u.contains("tiktok.com")));
    // A fresh launch has exactly the page we opened; a re-attached browser may
    // have anything open, so only reuse a TikTok tab there.
    let existing = tiktok.or(if launched { pages.first() } else { None });
    let target_id = match existing {
        Some(t) => t["targetId"].as_str().unwrap_or_default().to_owned(),
        None => cdp.browser_call("Target.createTarget", json!({ "url": url }))?["targetId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    };
    let attached = cdp.browser_call(
        "Target.attachToTarget",
        json!({ "targetId": target_id, "flatten": true }),
    )?;
    let session = attached["sessionId"]
        .as_str()
        .ok_or_else(|| Error::Protocol("attachToTarget returned no session".into()))?;
    cdp.set_session(session.to_owned());
    cdp.browser_call("Target.activateTarget", json!({ "targetId": target_id }))?;
    // Keep the page believing it is focused, so TikTok keeps rendering and
    // handling input while the window is in the background.
    cdp.call(
        "Emulation.setFocusEmulationEnabled",
        json!({ "enabled": true }),
    )?;
    // TikTok's replies to repost requests are the ground truth (an HTTP 200
    // can still say "refused"); the Network domain is how kramer reads them.
    // Small buffers: those replies are tiny, the video streams need none.
    cdp.call(
        "Network.enable",
        json!({ "maxResourceBufferSize": 262_144, "maxTotalBufferSize": 8_388_608 }),
    )?;
    cdp.watch("/tiktok/v1/upvote/");
    Ok(())
}
