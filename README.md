# TikTokStreak

[![CI](https://github.com/wangwavy/tiktok-streak/actions/workflows/ci.yml/badge.svg)](https://github.com/wangwavy/tiktok-streak/actions/workflows/ci.yml)
![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange)
![Windows, macOS, Linux, Docker](https://img.shields.io/badge/runs%20on-Windows%20%7C%20macOS%20%7C%20Linux%20%7C%20Docker-blue)
[![MIT license](https://img.shields.io/badge/license-MIT-green)](LICENSE)

Automatically keeps your TikTok streaks alive. Once a day it opens TikTok in the background, using the browser you already have, and messages the friends and group chats you picked.

## Install

You need [Rust](https://rustup.rs) 1.89+ and Chrome, Edge, Chromium or Brave.

```bash
git clone https://github.com/wangwavy/tiktok-streak
cd tiktok-streak
cargo install --path . --locked
```

## Set up

Run these from the `tiktok-streak` folder, where your settings and session are saved.

```bash
# Sign in and schedule the daily run
tiktok-streak login

# Pick who to message
tiktok-streak add @somefriend
tiktok-streak add --group "My Group"

# Send today's messages now
tiktok-streak run
```

It then runs every day at 00:01. If your computer is off, it runs after you next log in. On Windows the scheduled run goes through `tiktok-streakw.exe`, which has no console window, so nothing pops up.

## Commands

| Command | What it does |
| --- | --- |
| `status` | Show your session, schedule and today's sends |
| `list` | List the chats in your inbox |
| `disable @somefriend` | Pause a friend (`enable` to resume) |
| `remove @somefriend` | Remove a friend |
| `set-message @somefriend "hey"` | Give a friend their own message |
| `run --headed` | Send with the browser visible, to see what fails |
| `relogin` | Sign in again or switch accounts |

Run `tiktok-streak --help` for the rest.

## Settings

Use `tiktok-streak config set <key> <value>`, or edit the file with `tiktok-streak config edit`.

| Key | Default | What it does |
| --- | --- | --- |
| `message` | `🔥` | Message to send |
| `schedule.time` | `00:01` | Daily send time, 24-hour |
| `schedule.enabled` | `true` | Turn the daily run on or off |
| `notifications.webhook_url` | none | Discord, Slack or ntfy alert when a run fails |

See [`config.example.toml`](config.example.toml) for every option.

## Docker

<details>
<summary>Run it on a server</summary>

Sign in on a Linux desktop first. The container can't read a session saved on Windows or macOS.

```bash
mkdir data
export TIKTOK_STREAK_NO_SANDBOX=1
tiktok-streak --dir data config set schedule.enabled false
tiktok-streak --dir data login
tiktok-streak --dir data add @somefriend
```

Copy `data` into the repo folder on the server, set `TZ` in `docker-compose.yml` to your timezone, then start it:

```bash
sudo chown -R 10001:10001 data
docker compose up -d --build
```

</details>

## Performance

| 8 chats, Windows 11 | Original | TikTokStreak | Speedup |
| --- | --- | --- | --- |
| Full run | ~240 s | **~11 s** | ~22x |
| Already sent today | ~1,800 ms | **41 ms** | ~44x |
| `status` | ~2,500 ms | **948 ms** | ~2.6x |

The original is a mobile app, so its full run was timed on a desktop port.

## Limits

- It can't solve CAPTCHAs or renew an expired session. Run `tiktok-streak relogin` when that happens.
- It sends text and emoji, not stickers.

## Credits

Based on [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver). [MIT license](LICENSE).
