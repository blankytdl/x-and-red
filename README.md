# X and Reddit to Telegram

A monorepo containing two independent Telegram forwarders:

- **X**: forwards posts and media from an X home timeline.
- **Reddit**: monitors configured subreddits and forwards posts and media.

The applications use different runtimes and have separate configuration and persisted state. They can run independently or at the same time. They can also use the same Telegram bot token and channel.

## Repository layout

```text
x-to-telegram/       Python X timeline forwarder
reddit-to-telegram/  Rust Reddit forwarder
.github/workflows/   Shared CI and Reddit build/keepalive workflows
render.yaml          Render Blueprint for the Reddit service
```

## X forwarder (Python)

Requirements: Python 3.9+ and X API user-context credentials with Read access.

1. Open a terminal in `x-to-telegram`.
2. Install dependencies: `python -m pip install -r requirements.txt`.
3. Copy `.env.example` to `.env` and fill in the X API credentials, `TELEGRAM_BOT_TOKEN`, and `TELEGRAM_CHAT_ID`.
4. Load the environment variables and start the bot:

Linux/macOS:
```bash
set -a; source .env; set +a
python x_to_telegram.py
```

Windows PowerShell:
```powershell
Get-Content .env | Where-Object { $_ -match '^\s*[^#\s].*=' } | ForEach-Object {
  $k, $v = $_ -split '=', 2
  [Environment]::SetEnvironmentVariable($k.Trim(), $v.Trim(), 'Process')
}
python x_to_telegram.py
```

See [the X forwarder README](x-to-telegram/README.md) for settings, behavior, and troubleshooting.

## Reddit forwarder (Rust)

Requirements: Rust 1.80 or newer (the CI workflow uses Rust 1.88), plus Lightpanda and FFmpeg at runtime for browser/media features.

1. Open a terminal in `reddit-to-telegram`.
2. Copy `.env.example` to `.env` and set `TELEGRAM_BOT_TOKEN`, `DEFAULT_CHAT_ID`, and `SUBREDDITS`.
3. Run the tests and start the service:

```bash
cargo test --locked
cargo run --release
```

See [the Reddit forwarder README](reddit-to-telegram/README.md) and [testing notes](reddit-to-telegram/TESTING.md) for configuration and diagnostics.

## Shared Telegram destination

Each application reads its own environment file. Set the same `TELEGRAM_BOT_TOKEN` in both files to use the same bot. Set the X `TELEGRAM_CHAT_ID` and Reddit `DEFAULT_CHAT_ID` to the same channel ID or username. Add the bot as an administrator with permission to post.

Do not combine the two environment files: the settings and state stores are intentionally separate. Never commit real `.env` files, API keys, access tokens, or Reddit session cookies.

## CI and deployment

GitHub Actions runs the Python dependency/compile check and the Rust test/release build. The Reddit Altare workflow can also build a Debian 12-compatible release binary manually or when a version tag is pushed.

The root `render.yaml` Blueprint configures the Reddit Docker service. For the X forwarder, deploy `x-to-telegram` as a Python background process with start command `python x_to_telegram.py`, and provide its variables from `x-to-telegram/.env.example` in the host dashboard.

## State and operation

Run each forwarder as its own process. Each maintains its own progress state, retry behavior, polling schedule, and logs; restarting one does not reset or stop the other.
