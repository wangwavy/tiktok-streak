# TikTokStreak

Headless TikTok streak keeper written in Rust. It talks directly to your local Chrome, Edge, or Brave install over the Chrome DevTools Protocol (CDP), with no Android phone, emulator, Node runtime, or bundled browser.

Forked from [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver) and rewritten from the ground up for fast desktop automation.

## How it works

TikTok usernames change and inbox layouts move around. TikTokStreak resolves each friend's permanent numeric `user_id` and `conversation_id` (for both DMs and group chats) and saves them in `config.toml`.

When it runs, it opens `tiktok.com/messages` once in headless Chrome, blocks media and telemetry assets over CDP, dispatches messages across every due chat inside a single event-driven `MutationObserver` batch, and sweeps back through the chats to verify each bubble landed without TikTok's red failure icon before recording the day in `state.json`.

On Windows, logging in or running registers a Task Scheduler job automatically for 12:00 AM (or any time you set) plus a logon catch-up trigger. If your PC is off at midnight, the first boot sends today's streaks once networking comes up. Already-sent targets are skipped in ~31 ms.

## Requirements

- Rust (`cargo`) to build
- Google Chrome, Microsoft Edge, or Brave installed locally
- A TikTok account (you sign in once in a normal browser window so you handle 2FA or CAPTCHAs yourself)

## Quick start

```powershell
# 1. Build the release binary
cargo build --release

# 2. Sign into TikTok once (saves cookies in .profile and registers the scheduled task)
.\target\release\tiktok-streak.exe login

# 3. Add friends or group chats (resolves permanent IDs automatically)
.\target\release\tiktok-streak.exe add @somefriend
.\target\release\tiktok-streak.exe add --group "My Group"

# 4. Run once headlessly to check everything works
.\target\release\tiktok-streak.exe run --verbose
```

## Benchmarks

Measured on Windows 11 with Chrome 159 against 8 real targets (7 DMs and 1 group chat), comparing the original fork against the current Rust build:

| Metric | Original fork (`Jon2G/TiktokStreakSaver`) | TikTokStreak (latest) |
| --- | --- | --- |
| Platform and runtime | Android/iOS MAUI app (no headless desktop runner; Node Playwright desktop flow ~240 s for 8 targets) | Single native Rust binary (3.50 MB), raw Chrome CDP |
| Full 8-target headless run | ~240 s (30.0 s/target in desktop Playwright port) | 10.43 s (1.30 s/target, ~23x faster) |
| Daily skip (already sent) | ~1,800 ms | 47 ms (~38x faster) |
| Session check (`status`) | ~2,500 ms | 947 ms (~2.6x faster) |
| Target matching | Display name / `@handle` | Immutable `user_id` and `conversation_id` (DMs + groups) |
| Desktop scheduling | Manual / mobile only | Automatic Windows Task Scheduler (`00:00` + boot catch-up) |

Inside a live 8-target run, Chrome launches in ~682 ms, inbox hydration takes ~2.7 s, warm per-chat dispatch takes 276 to 498 ms, overlapped verification takes 99 to 286 ms per chat with 0 ms idle settle wait, and browser shutdown finishes in ~227 ms with 0 orphan processes.

## Managing friends, groups, and sessions

```powershell
# Check session cookie, schedule state, and today's send status
.\target\release\tiktok-streak.exe status

# List inbox conversations and their conversation_id values
.\target\release\tiktok-streak.exe list

# Add a friend or group (with optional per-target overrides)
.\target\release\tiktok-streak.exe add @handle
.\target\release\tiktok-streak.exe add @handle --message "gm 🔥" --days mon,tue,wed,thu,fri --priority -1
.\target\release\tiktok-streak.exe add --group "Group Name"

# Pause, resume, change a target's message, or remove it
.\target\release\tiktok-streak.exe disable @handle
.\target\release\tiktok-streak.exe enable @handle
.\target\release\tiktok-streak.exe set-message @handle "custom text"
.\target\release\tiktok-streak.exe set-message @handle --clear
.\target\release\tiktok-streak.exe remove @handle          # pass --all for multi-match

# Look up any @handle's permanent numeric user_id
.\target\release\tiktok-streak.exe resolve @handle

# Clear saved browser profile and sign in again (expired session or switching accounts)
.\target\release\tiktok-streak.exe relogin
.\target\release\tiktok-streak.exe logout
```

## Editing config and settings

You can edit `config.toml` directly (`config.example.toml` lists every option) or change individual settings from the CLI. Changing any `schedule.*` key syncs the Windows Scheduled Task automatically.

```powershell
# Print all active settings (webhook tokens redacted)
.\target\release\tiktok-streak.exe config show

# Update any key directly
.\target\release\tiktok-streak.exe config set message "🔥"
.\target\release\tiktok-streak.exe config set schedule.time 00:00
.\target\release\tiktok-streak.exe config set schedule.run_on_boot true
.\target\release\tiktok-streak.exe config set behavior.pacing_ms 0
.\target\release\tiktok-streak.exe config set notifications.webhook_url "https://discord.com/api/webhooks/..."

# Open config.toml in your editor (validates a copy before saving so typos cannot break it)
.\target\release\tiktok-streak.exe config edit

# Validate or create a starter config
.\target\release\tiktok-streak.exe config validate
.\target\release\tiktok-streak.exe config init

# Manage the Windows Scheduled Task directly (or use .\setup-task.ps1)
.\target\release\tiktok-streak.exe schedule status
.\target\release\tiktok-streak.exe schedule install
.\target\release\tiktok-streak.exe schedule remove
```

`run` flags:

- `--headed`: show the Chrome window
- `--force`: ignore today's `state.json` and weekday filters
- `--only <query>`: run only matching targets
- `--message "<text>"`: override the message for this run
- `--verbose`: print per-target dispatch/verify timings and phase breakdown
- `--no-schedule-sync`: skip updating the Windows Scheduled Task on this run
- `--log-file <path>`: append output to a log file (rotates at 512 KiB)

## Configuration reference

`config.toml`, `state.json`, `.profile/`, and `*.log` are gitignored so your cookies and friend list never leave your machine.

```toml
message = "🔥"
randomize = false
random_messages = ["🔥"]

[schedule]
enabled = true
time = "00:00"            # 24-hour local time (default 12:00 AM)
run_on_boot = true        # runs after logon if today's streaks were missed
boot_delay_secs = 45      # wait for Wi-Fi/Ethernet after logon
retry_count = 3           # Task Scheduler retries on failure
retry_interval_mins = 2
wake_to_run = false
task_name = "TikTokStreak"

[behavior]
headless = true
block_media = true
verify_delivery = true
settle_ms = 1000          # minimum wait before checking for red (!) failures
pacing_ms = 0             # extra delay between chats (0 = fastest)
max_retries = 2
run_timeout_secs = 180
# browser_path = "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"

[notifications]
webhook_url = ""          # optional HTTPS Discord, Slack, or ntfy webhook
notify_on_success = false
notify_on_failure = true
mention = ""              # optional prefix on failure alerts, e.g. "<@123456789>"

[[targets]]
label = "Example Friend (@handle)"
user_id = "1234567890123456789"
conversation_id = "0:1:1111111111111111111:1234567890123456789"
enabled = true
# message = "custom message 🔥"
# days = ["mon", "tue", "wed", "thu", "fri"]
# priority = 0
```

## Limitations

- TikTok Web does not expose the mobile app's native sticker picker, so messages use text or Unicode emoji like `🔥`.
- Headless runs cannot solve CAPTCHAs or expired sessions. If TikTok asks for verification, run `tiktok-streak relogin` (set `notifications.webhook_url` to get an alert if a scheduled run fails).
- Automated messaging runs against TikTok's Terms of Service. Keep frequency reasonable and use at your own risk.

## License

MIT (see [LICENSE](LICENSE)). Based on [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver).
