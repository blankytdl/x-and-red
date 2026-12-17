# Changes in this build

## X engine: Like button for your real X account
- Forwarded X posts now get an inline `❤️ Like @handle` button next to `🚫 Block @handle` when `X_AUTH_TOKEN` and `X_CT0` are set (the same login cookies as the For you feed; `FOR_YOU` does not need to be enabled). Without the cookies the Like button is not shown and blocking stays local as before.
- Pressing Like calls `POST https://api.x.com/1.1/favorites/create.json` with the post's status id and the same session cookies, `ct0` CSRF header and public web bearer token as blocking. The callback answer says `Liked @user on X` and the button changes to `❤️ Liked @handle` while keeping the rest of the keyboard (e.g. a `✅ Blocked @handle` label) intact. X's "already favorited" code 139 counts as success, so pressing again is harmless.
- Only the owner in a private chat with the bot or chat admins/creator in groups/channels can press the buttons; everyone else gets an alert and no X call is made. Liking never changes the bot's block list. Failures (expired cookies, CSRF mismatch, deleted/private post, rate limit) are reported briefly as `Could not like @user on X: ...` and logged as warnings, without leaking cookies or bearer tokens.
- Albums get both buttons in the follow-up message below them ("Block or like posts from @handle?"). The X account client moved to `x/src/x_api.rs` (`XAccount`) and now serves blocks, unblocks and likes; the shared cookie config is `XAccountSettings`. New tests cover button markup, like success/already-liked/failure callbacks, chat-admin permissions, malformed callbacks and keyboard preservation.
- Tests: X 95 passed, 0 failed.

## X engine: block users on your real X account too
- Admin `/block`, `/unblock` and the `🚫 Block @handle` post button now also block/unblock the user on the real X account behind `X_AUTH_TOKEN` and `X_CT0` (the same login cookies as the For you feed; `FOR_YOU` does not need to be enabled).
- X calls use `POST https://api.x.com/1.1/blocks/create.json` and `destroy.json` with the session cookies, `ct0` as `x-csrf-token`, and X's public web bearer token (`X_API_BASE` / `X_BEARER_TOKEN` are optional overrides for tests or if X rotates it). Cookie and bearer values are never logged or sent to Telegram.
- The bot's block list is still updated first, so forwarded posts stop even if X is down. Replies report both sides (`Blocked @user on X and in the bot.` / `... but the X block failed: ...`), X failures are logged as warnings, `/block` retries the X block on repeat, and `/unblock` also clears an X block the bot did not make. Button callback answers stay within Telegram's 200-character limit.
- Leaving both cookies empty keeps blocking local to the bot (replies say "in the bot only"); setting only one cookie is a startup error. New tests use a fake X block API to cover success, missing cookies, CSRF/auth failures, unblocking, and header/form assertions.
- Launcher: treats `X_BEARER_TOKEN` as a secret (redacted, not passed to Reddit), rejects half-configured `X_AUTH_TOKEN`/`X_CT0` pairs with a clear plan error, and the docs/env examples/Render config describe the shared cookies.
- Tests: X 92 passed, 0 failed.

## X engine: block X users with an admin code
- New optional `ADMIN_CODE`: private Telegram commands `/block @user CODE`, `/unblock @user CODE`, `/blocked CODE`, `/help`.
- Works across account feeds, reposts and the For-you feed (the resolved FxEmbed author is checked too).
- Blocked handles live in the existing state file and GitHub backup; skipped posts are marked seen so unblocking does not replay them.
- Commands are accepted only in private chats with the bot; wrong codes use constant-time comparison and are never logged or echoed. The active `ADMIN_CODE` is printed to the host log at startup (the X engine log always shows the active code; the launcher also prints a fixed code).
- Leave `ADMIN_CODE` empty and the X engine generates a random 6-word password (hyphen-separated) on every start and logs it; set `ADMIN_CODE` to a value for a fixed code, or `off` to disable admin commands and buttons. `.env.example`, `docs/x.env.example.orig` and `x/render.yaml` default to empty so the random password is generated out of the box.
- Forwarded X posts get an inline `🚫 Block @handle` button under them when `ADMIN_CODE` is set. Pressing it blocks the post's author; in groups/channels only chat admins/creator may press it, in private chats with the bot the owner may. The button turns into `✅ Blocked @handle`; albums get the button in a compact follow-up message because Telegram albums cannot carry inline keyboards.

## Reddit captions
- Telegram posts now contain only the title and the sender's name; the name is a link that opens the post.
- No subreddit, no `u/`, no "Open on Reddit". `INCLUDE_FOOTER` shows the sender line, `INCLUDE_REDDIT_LINK` makes it a link.
- A crosspost lookup that does not return JSON now logs the first characters of what came back (`answer_starts_with`).

## X engine: looks like a normal desktop browser (Chromium mode)
- Real Chrome user-agent of the same version as the running engine (no "HeadlessChrome"), matching client hints, 1366x900 window, en-US.
- No automation flag, `navigator.webdriver` is false, `window.chrome` exists.
- The page script waits, scrolls about one screen in small uneven steps, pauses to "read" and sometimes scrolls back up.
  Reposter detection (`socialContext` -> "Name reposted") is unchanged.
- Chromium now gets a fresh profile folder per start (a stale lock from a killed Chrome made every restart fail) and it is deleted on stop.
- Only `Page.*` browser events are remembered: a real X page fires hundreds of network events and the old cap of 64 could hide the load event.
- `chrome-headless-shell` is detected and not given `--headless=new`.
- Scroll time budget raised to match the slower pace.

## Launcher
- `XB_BROWSER_KIND=chromium` no longer demands the Lightpanda binary for X, checks that `XB_BROWSER_BIN` exists, and a Chrome path
  can no longer be mistaken for the Lightpanda binary that Reddit uses.

Tests: X 69 passed (including the real-Lightpanda browser tests), Reddit 72 passed. Not tested: real x.com, real Chrome.

## Error logs for intended features
Every feature that can silently fail now logs. Level `ERROR` = a feature is broken, `WARN` = degraded.
- `real-user profile NOT fully applied ... Failed steps: ...` lists each browser setting Chrome refused (user agent, window size, language, automation cover). On success: `real-user profile applied`.
- After each For-you read the page itself is checked: `navigator.webdriver is true`, user agent still says Headless, wrong window width, and `human-like scrolling NOT working` (page never moved) are each logged as an error.
- `repost detection NOT working for this label: "..."` when X shows a repost label the bot cannot read (for example a non-English UI), instead of silently dropping the reposter's name.
- `For you page read posts=.. reposts=.. ads=.. scrolled_px=.. features_ok=..` is logged on every successful read.
- `For you is backing off` now includes `failures_in_a_row` and `last_error`, so a backoff no longer looks like a hang. After 3 failures in a row an `ERROR` says the feature is down. `For you feed works again` is logged on recovery.
- `ALL account feeds failed this cycle` when every X_ACCOUNTS feed fails.
- Lightpanda start logs a warning that the real-user checks are only active with `XB_BROWSER_KIND=chromium`.
- Reddit: `caption link NOT working` (no permalink) and `caption sender NOT found` (no author).
Tests: X 70 passed, Reddit 72 passed.

## Startup command
`.gitignore` now ignores the built binaries and Lightpanda that the panel startup command copies into the repo folder.

## A wrong X browser path no longer stops Reddit
- If `XB_BROWSER_KIND=chromium` is set but `XB_BROWSER_BIN` is missing or wrong, the launcher used to abort everything. Now it prints
  `WARNING: X ERROR: ...` and starts Reddit normally; X falls back to Lightpanda (which probably cannot run X's JavaScript).
- New `scripts/install-chrome.sh`: one-time download of chrome-headless-shell (Chrome for Testing, linux64) with a check for missing system libraries.
