# TikTokStreak

A command-line tool that keeps your TikTok streaks alive. Once a day it opens TikTok in the background, in the browser you already have, and sends a message to the friends and group chats you picked.

It runs on Windows, macOS and Linux, or in Docker on a server.

> [!WARNING]
> Automated messaging is against TikTok's Terms of Service. Use it at your own risk.

## Install

You need Chrome, Edge, Chromium or Brave, and [Rust](https://rustup.rs) 1.89 or newer. There is no prebuilt download, so build it from source:

```bash
git clone https://github.com/wangwavy/tiktok-streak
cd tiktok-streak
cargo install --path . --locked
```

## Set up

Run these from the `tiktok-streak` folder. Your settings and TikTok session are saved there and ignored by git.

```bash
tiktok-streak login                    # opens a browser window to sign in
tiktok-streak add @somefriend
tiktok-streak add --group "My Group"
tiktok-streak run                      # sends today's messages now
```

Signing in also schedules the daily run for midnight. If your computer is off at that time, the messages go out after you next log in.

## Commands

```bash
tiktok-streak status                   # session, schedule and who has been sent to today
tiktok-streak list                     # chats in your inbox
tiktok-streak disable @somefriend      # pause; use enable to resume
tiktok-streak remove @somefriend
tiktok-streak run --headed             # show the browser, useful when something fails
tiktok-streak relogin                  # sign in again or switch accounts
```

Run `tiktok-streak --help` for the rest.

## Settings

The default message is 🔥. Change settings with `config set`, or open the whole file with `tiktok-streak config edit`:

```bash
tiktok-streak config set message "good morning"
tiktok-streak config set schedule.time 08:30
tiktok-streak config set schedule.enabled false   # stop the daily run
tiktok-streak set-message @somefriend "just for you"
```

[`config.example.toml`](config.example.toml) lists every option.

## Docker

Sign in on a Linux desktop first. A session saved on Windows or macOS can't be read inside the container.

```bash
mkdir data
export TIKTOK_STREAK_NO_SANDBOX=1      # saves the session in a form the container can read
tiktok-streak --dir data config set schedule.enabled false   # the container does the scheduling
tiktok-streak --dir data login
tiktok-streak --dir data add @somefriend
```

If the server is another machine, copy `data` into the repo folder there. Set `TZ` in `docker-compose.yml` to your timezone, then start it:

```bash
sudo chown -R 10001:10001 data
docker compose up -d --build
docker compose logs -f
```

## Limits

- It can't solve CAPTCHAs or renew an expired session. When that happens, run `tiktok-streak relogin`. To be told about failed runs, set `notifications.webhook_url` to a Discord, Slack or ntfy webhook.
- It sends text and emoji only, not TikTok stickers.

## Credits

Based on [Jon2G/TiktokStreakSaver](https://github.com/Jon2G/TiktokStreakSaver). MIT licensed, see [LICENSE](LICENSE).
