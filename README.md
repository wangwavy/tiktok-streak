# TikTokStreak

Headless cross-platform TikTok streak keeper written in Rust. It talks directly to your local Chrome, Edge, Chromium, or Brave install over the Chrome DevTools Protocol (CDP), with no Android phone, emulator, Node runtime, or bundled browser.

Forked from [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver) and rewritten for Windows, macOS, Linux, and Docker/VPS automation.

## How it works

TikTok usernames change and inbox layouts move around. TikTokStreak resolves each friend's permanent numeric `user_id` and `conversation_id` (for both DMs and group chats) and saves them in `config.toml`.

When it runs, it opens `tiktok.com/messages` once in headless Chrome, blocks media and telemetry assets over CDP, dispatches messages across every due chat inside a single event-driven `MutationObserver` batch, and sweeps back through the chats to verify each bubble landed without TikTok's red failure icon before recording the day in `state.json`.

Logging in or running registers a native daily schedule for 12:00 AM (or any time you set) with boot/login catch-up:

- Windows: Task Scheduler (`CalendarTrigger` + `LogonTrigger` + retries)
- macOS: `launchd` LaunchAgent (`~/Library/LaunchAgents`)
- Linux: `systemd --user` timer (`Persistent=true`) with automatic `crontab` fallback
- Docker / VPS: built-in 24/7 `daemon` command with `SIGTERM` shutdown and log rotation

If your machine is off at midnight, the first boot sends today's streaks once networking comes up. Already-sent targets are skipped in ~31 to 47 ms.

## Requirements

- Rust (`cargo`) to build, or download a prebuilt binary from Releases
- Google Chrome, Chromium, Microsoft Edge, or Brave installed locally (or set `CHROME_BIN` / `behavior.browser_path`)
- A TikTok account (you sign in once in a normal browser window so you handle 2FA or CAPTCHAs yourself)

## Quick start

```bash
# 1. Build the release binary
cargo build --release

# 2. Sign into TikTok once (saves cookies in .profile and registers the daily schedule)
./target/release/tiktok-streak login

# 3. Add friends or group chats (resolves permanent IDs automatically)
./target/release/tiktok-streak add @somefriend
./target/release/tiktok-streak add --group "My Group"

# 4. Run once headlessly to check everything works
./target/release/tiktok-streak run --verbose
```

On Windows PowerShell, use `.\target\release\tiktok-streak.exe` in place of `./target/release/tiktok-streak`.

## Docker / 24/7 VPS deployment

Chromium encrypts saved cookies using OS-bound keys (Windows DPAPI, macOS Keychain), so a `.profile/` folder created on Windows or macOS cannot be decrypted inside Linux Docker. To run inside Docker on a Linux server or Raspberry Pi, sign in once on Linux (with `TIKTOK_STREAK_NO_SANDBOX=1` or `--password-store=basic` over X11/VNC) and place your `config.toml` and Linux `.profile/` inside `./data/`:

```bash
mkdir -p data
cp config.toml data/
cp -r .profile data/

# Edit TZ in docker-compose.yml to your IANA timezone (e.g. Asia/Singapore, America/New_York)
# On Linux hosts, ensure ./data is writable by the container user (or export UID/GID)
docker compose up -d --build

# Check logs or trigger a manual status check
docker compose logs -f
docker compose exec tiktok-streak tiktok-streak --dir /data status
```

Outside Docker, you can also run the built-in scheduler loop directly on any OS:

```bash
./target/release/tiktok-streak daemon --log-file last-run.log
```

## Benchmarks

Measured on Windows 11 with Chrome 159 against 8 real targets (7 DMs and 1 group chat), comparing the original fork against the current Rust build:

| Metric | Original fork (`Jon2G/TiktokStreakSaver`) | TikTokStreak (latest) |
| --- | --- | --- |
| Platform and runtime | Android/iOS MAUI app (no headless desktop runner; Node Playwright desktop flow ~240 s for 8 targets) | Single native Rust binary (3.56 MB) for Windows, macOS, Linux, and Docker |
| Full 8-target headless run | ~240 s (30.0 s/target in desktop Playwright port) | ~10.4 to 11.0 s (1.30 to 1.37 s/target, ~22x faster) |
| Daily skip (already sent) | ~1,800 ms | 41 ms (~44x faster) |
| Session check (`status`) | ~2,500 ms | 948 ms (~2.6x faster) |
| Target matching | Display name / `@handle` | Immutable `user_id` and `conversation_id` (DMs + groups) |
| Scheduling | Mobile only | Native Windows Task Scheduler, macOS `launchd`, Linux `systemd`/`cron`, and `daemon` |

Inside a live 8-target run, Chrome launches in ~649 ms, inbox hydration takes ~2.7 s, warm per-chat dispatch takes 340 to 486 ms, overlapped verification takes 144 to 294 ms per chat with 0 ms idle settle wait, and browser shutdown finishes in ~271 ms with 0 orphan processes.

## Managing friends, groups, and sessions

```bash
# Check session cookie, schedule state, and today's send status
tiktok-streak status

# List inbox conversations and their conversation_id values
tiktok-streak list

# Add a friend or group (with optional per-target overrides)
tiktok-streak add @handle
tiktok-streak add @handle --message "gm 🔥" --days mon,tue,wed,thu,fri --priority -1
tiktok-streak add --group "Group Name"

# Pause, resume, change a target's message, or remove it
tiktok-streak disable @handle
tiktok-streak enable @handle
tiktok-streak set-message @handle "custom text"
tiktok-streak set-message @handle --clear
tiktok-streak remove @handle          # pass --all for multi-match

# Look up any @handle's permanent numeric user_id
tiktok-streak resolve @handle

# Clear saved browser profile and sign in again (expired session or switching accounts)
tiktok-streak relogin
tiktok-streak logout
```

## Editing config and settings

You can edit `config.toml` directly (`config.example.toml` lists every option) or change individual settings from the CLI. Changing any `schedule.*` key syncs your OS scheduler automatically.

```bash
# Print all active settings (webhook tokens redacted)
tiktok-streak config show

# Update any key directly
tiktok-streak config set message "🔥"
tiktok-streak config set schedule.time 00:00
tiktok-streak config set schedule.run_on_boot true
tiktok-streak config set behavior.pacing_ms 0
tiktok-streak config set notifications.webhook_url "https://discord.com/api/webhooks/..."

# Open config.toml in your editor (validates a copy before saving so typos cannot break it)
tiktok-streak config edit

# Validate or create a starter config
tiktok-streak config validate
tiktok-streak config init

# Manage your OS scheduled task directly (Windows / macOS / Linux)
tiktok-streak schedule status
tiktok-streak schedule install
tiktok-streak schedule remove
```

`run` flags:

- `--headed`: show the browser window
- `--force`: ignore today's `state.json` and weekday filters
- `--only <query>`: run only matching targets
- `--message "<text>"`: override the message for this run
- `--verbose`: print per-target dispatch/verify timings and phase breakdown
- `--no-schedule-sync`: skip updating the OS scheduled task on this run
- `--log-file <path>`: append output to a log file (rotates at 512 KiB)

## Configuration reference

`config.toml`, `state.json`, `.profile/`, `data/`, and `*.log` are gitignored so your cookies and friend list never leave your machine.

```toml
message = "🔥"
randomize = false
random_messages = ["🔥"]

[schedule]
enabled = true
time = "00:00"            # 24-hour local time (default 12:00 AM)
run_on_boot = true        # runs after boot/logon if today's streaks were missed
boot_delay_secs = 45      # wait for Wi-Fi/Ethernet after boot/logon
retry_count = 3           # retries on failure
retry_interval_mins = 2
wake_to_run = false       # Windows only
task_name = "TikTokStreak"

[behavior]
headless = true
block_media = true
verify_delivery = true
settle_ms = 1000          # minimum wait before checking for red (!) failures
pacing_ms = 0             # extra delay between chats (0 = fastest)
max_retries = 2
run_timeout_secs = 180
# browser_path = "/usr/bin/chromium"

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
