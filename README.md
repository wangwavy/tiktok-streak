# tiktok-streak

Headless TikTok streak keeper written in Rust. It drives your local Chrome or Edge install directly over the Chrome DevTools Protocol (CDP), so it needs no Android phone, no emulator, no Node runtime, and no bundled browser.

Originally forked from [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver) and rewritten for desktop automation.

## Why this exists

TikTok handles change and inbox layouts shift. This tool locks onto each friend's permanent numeric `user_id` and `conversation_id` (including group chats), opens `tiktok.com/messages` once in headless Chrome, dispatches messages across every due chat, and verifies that each bubble landed without TikTok's red failure icon before recording the day in `state.json`.

On Windows, it registers a Task Scheduler job automatically for 12:00 AM (or whatever time you set in `config.toml`) with a logon catch-up trigger. If your PC is off at midnight, the first boot sends today's streaks once networking comes up. Already-sent targets are skipped in ~30 ms.

## Requirements

- Rust toolchain (`cargo`) to build
- Google Chrome, Microsoft Edge, or Brave installed locally
- A TikTok account (you sign in once in a normal browser window so you handle any 2FA or CAPTCHA yourself)

## Quick start

```powershell
# 1. Build the release binary
cargo build --release

# 2. Sign into TikTok once (saves cookies in .profile and installs the scheduled task)
.\target\release\tiktok-streak.exe login

# 3. Add friends or group chats (resolves immutable IDs automatically)
.\target\release\tiktok-streak.exe add @somefriend
.\target\release\tiktok-streak.exe add --group "My Group"

# 4. Run once headlessly to verify
.\target\release\tiktok-streak.exe run --verbose
```

## Managing targets and config

You can edit `config.toml` by hand (`config.example.toml` shows all fields) or manage everything from the CLI:

```powershell
# Inspect session cookie, schedule state, and today's send status
.\target\release\tiktok-streak.exe status

# List inbox chats and their immutable conversation_id values
.\target\release\tiktok-streak.exe list

# Add or update a friend / group
.\target\release\tiktok-streak.exe add @handle
.\target\release\tiktok-streak.exe add --group "Group Name"

# Remove by exact label, user_id, conversation_id, or unique substring (--all for multi-match)
.\target\release\tiktok-streak.exe remove @handle

# Resolve any @handle to its numeric user_id
.\target\release\tiktok-streak.exe resolve @handle

# Wipe the saved browser profile and sign in again (e.g. session expired or switching accounts)
.\target\release\tiktok-streak.exe relogin

# Manage the Windows Scheduled Task manually (normally synced automatically on login/run)
.\target\release\tiktok-streak.exe schedule status
.\target\release\tiktok-streak.exe schedule install
.\target\release\tiktok-streak.exe schedule remove
```

Useful `run` flags:

- `--headed`: show Chrome while running
- `--force`: ignore today's `state.json` and send again
- `--only <query>`: run only matching targets
- `--message "<text>"`: override the message for one run
- `--verbose`: print chat selection and inbox logs

## Configuration

Copy `config.example.toml` to `config.toml` (or let `add` create it). `config.toml`, `state.json`, `.profile/`, and `*.log` are gitignored so cookies and friend lists stay local.

```toml
message = "🔥"
randomize = false
random_messages = ["🔥"]
webhook_url = ""          # optional HTTPS Discord or ntfy webhook for failure alerts
notify_on_success = false

[schedule]
enabled = true
time = "00:00"            # 24-hour local time (default 12:00 AM)
run_on_boot = true        # runs 45s after logon if today's streaks were missed
wake_to_run = false
task_name = "TikTokStreak"
```

Changing `schedule.time`, `run_on_boot`, or `enabled = false` takes effect on the next `run` or `schedule install`.

## Benchmarks

Measured on Windows 11 with Chrome 159 against 8 real targets (7 DMs and 1 group chat):

| Workload | Node Playwright (profile flow) | Rust v0.1.0 (sequential) | Rust v0.2.0 (pipelined + asset blocking) |
| --- | --- | --- | --- |
| Full 8-target headless run | ~240 s (30.0 s for 1 target) | 42.8 s (5.35 s/target) | 19.8 s (2.48 s/target) |
| Daily skip (already sent) | ~1,800 ms | 60 ms | 31 ms |
| `status` cookie check | ~2,500 ms | 1,554 ms | 1,039 ms |

The speedup comes from blocking non-essential images, video previews, fonts, and telemetry over CDP `Network.setBlockedURLs`, pipelining sends inside a single `/messages` SPA session, and verifying all chats in one sweep after a shared server settle window instead of sleeping 2.2 seconds after every target.

## Limitations

- TikTok Web does not expose the mobile app's native sticker picker, so sends use text or Unicode emoji (like `🔥`).
- Headless runs cannot solve CAPTCHAs or expired sessions. If TikTok prompts for verification, run `tiktok-streak relogin` (set `webhook_url` if you want an alert when a scheduled run fails).
- Automated messaging runs against TikTok's Terms of Service. Keep frequency reasonable and use at your own risk.

## License

MIT (see [LICENSE](LICENSE)). Based on [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver).
