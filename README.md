# kramer

blazing-fast rust-native bulk remover for tiktok reposts. 



## use

```sh
cargo build --release
./target/release/kramer          # kramer.exe on Windows
```

1. on first run kramer asks whether your TikTok account signs in with Google.

   - **y**: a sign-in window opens first. Google blocks sign-in in browsers
     that are being automated, so kramer does not control this window (and
     nothing is removed in it). Follow its instructions: open the TikTok login,
     sign in ("Continue with Google"), then **close the whole window** (macOS:
     quit the browser). kramer then opens its own window, already logged in.
   - **n** / Enter: skip it and log in in kramer's window instead.

   your answer and your login are saved in kramer's profile: later runs skip
   the question and open straight into your logged-in session. If TikTok ever
   logs you out (or you want another account), run `kramer --login`.

2. then it asks how far back to go: type a month like `2025-04` to remove
   your reposts back to around then and keep older ones, or press Enter to
   remove all of them. (`--until 2025-04` skips the question.)

3. nothing else to do. once you are logged in, kramer opens your profile and
   clicks the **Reposts** tab by itself. TikTok hides that tab once your
   newest reposts are gone (its first page of history comes back empty);
   the tab still works, so kramer un-hides it and clicks it.

4. it loads your repost history before removing anything: scrolling so
   TikTok fetches page after page (waiting out its spinner), or, while the
   grid is still empty, switching Videos → Reposts, which makes TikTok fetch
   the next page. it stops where the history passes your month (10 videos in
   a row posted before it; reposts are listed newest first) or where TikTok
   fetches nothing more, then removes everything loaded, newest first. the
   button in the bottom-left corner turns green.

5. then a For You → Profile hop brings a fresh history from the top, to
   retry failures and confirm nothing is left. it never reloads the page or
   leaves for anywhere else. if TikTok starts refusing removals it cools down
   (1 min, doubling up to 10) and resumes by itself, so you can leave it
   running overnight.

6. click the button to pause or resume. when nothing is left it turns blue
   (**DONE**); click it to run again.


### params

| Flag | Meaning |
| --- | --- |
| `--until <DATE>` | Remove reposts back to this date (`2025-04` or `2025-04-15`), keep older ones (default: ask; without a terminal: all) |
| `--login` | Sign in again in a normal window (session expired, other account) |
| `--browser <PATH>` | Browser executable (default: Chrome, then Brave, then Edge) |
| `--profile <DIR>` | Profile dir holding your login (default: `%LOCALAPPDATA%\kramer\profile`, `~/Library/Application Support/kramer/profile`, or `~/.local/share/kramer/profile`) |
| `--url <URL>` | First page to open (default `https://www.tiktok.com/`) |
| `--headless` | No window (automation/CI) |
| `--once` | Exit after one sweep and close the browser; exit code 2 if anything could not be removed |

Running `kramer` again while its browser is still open re-attaches to that
window instead of starting a second one.

Chrome shows "You are using an unsupported command-line flag:
--disable-blink-features=AutomationControlled" in kramer's window. That is
expected: without that flag TikTok sees an automated browser and hides the
Reposts tab. Dismiss the bar with its ×.


## build

```sh
cargo test            # unit tests + end-to-end run against tests/fixture/tiktok.html
cargo clippy --all-targets
```
