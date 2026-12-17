# Telegram forwarder: Reddit + X in one bot (Altare)

One start command, one `.env`, one console. Underneath, two proven engines run side by side:

| Engine | What it forwards | How |
|---|---|---|
| `reddit/` | Up to **10 subreddits** | old.reddit.com through the Lightpanda browser |
| `x/` | Up to **10 X accounts** (+ optional For-you feed) | free Nitter RSS + FxEmbed, no X API key |

`launcher.py` (Python 3.8+, no packages to install) reads `.env` once and gives each engine its own state file,
temp folder, browser port and health port so they never collide. It restarts a crashed engine, stops both cleanly,
restores the executable bit on uploaded files, and hides tokens/cookies from the console.

## Deploy on Altare
1. GitHub: push this folder to a repo, then **Actions -> Altare build -> Run workflow**. It tests and builds both engines on
   Debian 12 (old-glibc safe) and bundles `reddit-telegram-bot`, `x-telegram-bot`, `lightpanda` (pinned 1.0.3,
   checksum-verified), `launcher.py` and `.env.example`.
2. Download the artifact and upload **all its files** to the server's file manager (same folder).
3. Rename `.env.example` to `.env` and fill in the token and channels. Make your bot an admin of every channel.
4. Set the startup command to `python3 launcher.py`.
5. Run `python3 launcher.py check` once (console). It tests Telegram, one subreddit, every X feed and FxEmbed and sends nothing.
6. Start the server. The first run only records existing posts; new ones are forwarded from then on.

Optional: upload static `ffmpeg` and `ffprobe` next to the launcher. Without them Reddit videos are sent without audio and
oversized images cannot be resized.

## Settings
Everything is in `.env.example` (about 60 settings, defaults already tuned for a small panel server). The ones you will touch:

| Setting | Meaning |
|---|---|
| `TELEGRAM_BOT_TOKEN`, `DEFAULT_CHAT_ID` | required |
| `SUBREDDIT_1..10_NAME` / `_CHAT_ID` | 10 subreddits, each to its own channel (or `SUBREDDITS=a=@c1,b`) |
| `X_ACCOUNTS=NASA=@c1,esa,...` | up to 10 accounts, optional channel per account |
| `X_AUTH_TOKEN`, `X_CT0` | X login cookies: enable the For you feed with `FOR_YOU=true`, and let admin `/block`/`/unblock` and the post `❤️ Like`/`🚫 Block` buttons act on your real X account (like posts, block/unblock users); leave both empty to keep blocking inside the bot and hide the Like button |
| `MEDIA_ONLY`, `MIN_LIKES`, `MAX_AGE_HOURS`, `ALLOW_NSFW` | filters |
| `ADMIN_CODE` | X engine admin commands (`/block`, `/unblock`, `/blocked`) in a private chat with the bot and `❤️ Like @user` / `🚫 Block @user` buttons under forwarded X posts; also likes posts and blocks/unblocks users on the real X account when `X_AUTH_TOKEN` and `X_CT0` are set; leave empty for a random 6-word password printed in the host log on each start, or set `off` to disable |
| `RD_<NAME>` / `XB_<NAME>` | override any setting for the Reddit / X engine only |

Deliberate default changes: Render-only features off (`SELF_PING_ENABLED`, `HEALTH_ENABLED`), `ALLOW_NSFW=false`,
`MAX_SUBREDDITS=10`, `MAX_ACCOUNTS=10`, polling 900 s (Reddit) and 300 s (X). Do not set a shared `STATE_PATH`: the launcher
ignores it on purpose and uses `DATA_DIR` (`seen_posts.json` for Reddit, `x_seen.json` for X).

## Honest status
- **Tested here:** the launcher, with stand-in engine binaries: per-engine settings and isolation, secret redaction, executable-bit fix,
  crash backoff and give-up, out-of-memory hint, clean SIGTERM and console `stop`, and every error message.
  All 60 `.env.example` keys were checked against the Rust sources.
- **Not tested here:** the Rust code. There is no Rust toolchain in my sandbox, so I did not touch either engine's code; the CI
  build is the first compile. Neither engine has been run against the real x.com / Reddit by me. The X engine's own README says the
  same, and whether Lightpanda can run X's JavaScript (For-you feed) is its biggest unknown. Account mode does not need it.
- **Not a single binary.** Merging both into one Rust program would mean editing ~700 KB of code I cannot compile here, so the
  engines stay separate and unmodified. Two processes use more RAM than one; the Reddit browser shuts down between polls to offset this.
- **Public Nitter instances come and go.** Add several to `RSS_SOURCES` or self-host one.
- Two engines writing into the *same* channel share Telegram's flood limit; both back off on 429, but separate channels are smoother.
- I could not open the Altare console (login required), so the startup command and "Python is available" are assumptions.

Engine documentation: `docs/REDDIT_ENGINE.md`, `docs/X_ENGINE.md`.
