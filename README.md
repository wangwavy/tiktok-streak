<p align="center">
  <img src="./assets/logo.png" width="96" height="96" alt="TikTokStreak logo" />
</p>

<h1 align="center">TikTokStreak</h1>

<p align="center">Automatically keep your TikTok streaks alive in the background using the browser you already have.</p>

<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#commands">Commands</a> ·
  <a href="#settings">Settings</a> ·
  <a href="#docker">Docker</a> ·
  <a href="#development">Development</a> ·
  <a href="#limits">Limits</a> ·
  <a href="#license">License</a>
</p>

TikTokStreak opens TikTok once a day in a headless browser and messages the friends and group chats you pick. It speaks Chrome DevTools Protocol directly to Chrome, Edge, Chromium, or Brave with no WebDriver, Playwright, or Node runtime.

- **Runs on its own.** Registers with Windows Task Scheduler, macOS launchd, or Linux systemd/cron to run at `00:01`. If your computer is off, it catches up when you log in, and failed runs retry every hour for the rest of the day.
- **Locks onto permanent IDs.** Saves TikTok user and conversation IDs so friend handle or nickname changes do not break your streaks.
- **Checks before sending.** Confirms whose chat is open before typing, records each send on disk before clicking, and verifies the bubble stayed sent so crashes or retries do not double-send.
- **Quiet on desktop.** Scheduled runs on Windows launch through `tiktok-streakw.exe` with no console window, so nothing pops up.
- **Works on a server too.** Includes a built-in `daemon` loop and Dockerfile for 24/7 headless Linux hosts.

## Install

You need:

- [Rust](https://rustup.rs) 1.89 or newer (or a prebuilt binary from [Releases](https://github.com/wangwavy/tiktok-streak/releases)). On Linux, building from source also needs a C compiler (`sudo apt install build-essential`).
- Chrome, Edge, Chromium, or Brave.

### 1. Get the app

```bash
cargo install --git https://github.com/wangwavy/tiktok-streak --locked
```

This installs `tiktok-streak` (and `tiktok-streakw.exe` on Windows).

### 2. Sign in and pick chats

Make a folder for your config and session, open a terminal in it, and run:

```bash
tiktok-streak login
tiktok-streak add @somefriend
tiktok-streak add --group "My Group"
```

### 3. Start it

Run this in the same folder to send today's messages and install the daily schedule:

```bash
tiktok-streak run
```

It then runs every day at `00:01` local time. On Linux with systemd, user timers only run while you are logged in unless you run `loginctl enable-linger` once.

## Commands

| Command | What it does |
| :--- | :--- |
| `login` | Open a visible browser once to sign in and save your session |
| `relogin` | Clear the saved session and sign in again |
| `logout` | Delete the saved `.profile` session |
| `add @somefriend` | Add a friend using permanent TikTok IDs (`--group "Name"` for groups) |
| `remove @somefriend` | Remove a friend or group from `config.toml` |
| `disable @somefriend` | Pause a friend or group (`enable` to resume) |
| `set-message @somefriend "hey"` | Set a per-target message (`--clear` to revert) |
| `run` | Send today's messages and sync the daily schedule |
| `run --headed` | Send with the browser visible to see what happens |
| `status` | Show your session, schedule, and today's sends |
| `list` | List conversations in your inbox with their IDs |
| `resolve @somefriend` | Look up a handle's permanent numeric user ID |
| `schedule status` | Check, install, or remove the OS scheduled task |
| `daemon` | Run the built-in 24/7 scheduler loop |

Pass `--dir <path>` to point any command at another folder. Run `tiktok-streak --help` for all flags.

## Settings

Change settings with `tiktok-streak config set <key> <value>`, inspect them with `tiktok-streak config show`, or edit the file with `tiktok-streak config edit`.

| Key | Default | What it does |
| :--- | :--- | :--- |
| `message` | `🔥` | Default message to send |
| `schedule.time` | `00:01` | Daily send time, 24-hour local time. Scheduled runs send nothing before it |
| `schedule.enabled` | `true` | Turn the OS daily task on or off (`daemon` ignores this) |
| `schedule.run_on_boot` | `true` | Catch up missed runs after login or boot |
| `behavior.verify_delivery` | `true` | Check sent bubbles for TikTok failure icons after settling |
| `notifications.webhook_url` | none | HTTPS Discord, Slack, or ntfy webhook for alerts (at most one failure alert per day on scheduled runs) |

See [`config.example.toml`](./config.example.toml) for every option.

## Docker

Sign in on a Linux desktop first. The container cannot decrypt a browser profile saved on Windows or macOS.

```bash
mkdir data
tiktok-streak --dir data config set schedule.enabled false
tiktok-streak --dir data login
tiktok-streak --dir data add @somefriend
```

Copy `data` into the repo folder on your server, set `TZ` in [`docker-compose.yml`](./docker-compose.yml) to your timezone, then start the container:

```bash
sudo chown -R 10001:10001 data
docker compose up -d --build
```

To run the container as your own user instead of `10001`, put `UID=<id>` and `GID=<id>` in a `.env` file next to `docker-compose.yml`.

## Performance

| 8 chats, Windows 11 | Original | TikTokStreak | Speedup |
| :--- | :--- | :--- | :--- |
| Full run | ~240 s | **~11 s** | ~22x |
| Already sent today | ~1,800 ms | **~30 ms** | ~60x |
| `status` | ~2,500 ms | **~950 ms** | ~2.6x |

The original project is a mobile app, so its full run was timed on a desktop port.

## Development

```bash
git clone https://github.com/wangwavy/tiktok-streak
cd tiktok-streak
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

`cargo test` runs unit tests, CLI tests, and headless browser tests against a fake inbox ([`tests/mock_inbox.html`](./tests/mock_inbox.html)). It never opens TikTok. If no supported browser is installed, the browser tests are skipped.

Any test against real TikTok must go to your own account first, never to a friend. Keep test data in a separate folder so your real config, session, and schedule stay untouched:

```bash
mkdir ../streak-test
tiktok-streak --dir ../streak-test config set schedule.enabled false
tiktok-streak --dir ../streak-test login

# Open a chat with yourself on TikTok first
tiktok-streak --dir ../streak-test add @yourself

# Confirm your own handle is the only target before sending
tiktok-streak --dir ../streak-test config show
tiktok-streak --dir ../streak-test run --no-schedule-sync --message "test"
```

## Limits

- It cannot solve CAPTCHAs or renew an expired session. Run `tiktok-streak relogin` when that happens.
- It sends text and emoji, not stickers.
- It only sends when it is certain whose chat is open. A friend is matched by the `@handle` TikTok shows in the chat; if that handle is missing or changed, TikTok is asked once who it belongs to.
- A group chat has no handle, so it is matched by its name. If another chat shares that name, nothing is sent to that group. If its open title differs from its inbox row name, it is opened twice to confirm, which requires another chat in the same run (or setting that title as the target's `label`).

## License

Based on [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver). Released under the [MIT License](./LICENSE), © 2024 jon2g, © 2027 wangwavy.
