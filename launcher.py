#!/usr/bin/env python3
"""
Telegram forwarder launcher for Altare (Pterodactyl-style panels).

One start command and one .env run both engines side by side:
  reddit-telegram-bot   Reddit -> Telegram   (old.reddit.com through Lightpanda)
  x-telegram-bot        X      -> Telegram   (Nitter RSS + FxEmbed, optional For-you feed)

What it does for you
  * reads .env (or ENV_FILE) once; real environment variables / panel variables win
  * gives each engine its own state file, temp dir, browser port and health port so they never collide
  * RD_<NAME> / XB_<NAME> override <NAME> for the Reddit / X engine only (e.g. XB_POLL_INTERVAL_SECS)
  * restores the executable bit on uploaded binaries (panel uploads drop it)
  * restarts an engine that crashes (backoff), stops cleanly on SIGTERM / SIGINT / "stop" typed in the console
  * hides tokens and cookies from console output
  * `python3 launcher.py check` tests your setup without sending anything

Needs only Python 3.8+ (standard library). Usage:  python3 launcher.py [run|check]
"""
from __future__ import annotations

import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

VERSION = "1.0.0"
HERE = Path(__file__).resolve().parent
PANEL = Path("/home/container")
STOP = threading.Event()
USER_STOP = threading.Event()
OUT_LOCK = threading.Lock()

TRUE = ("1", "true", "yes", "on")
SECRET_KEYS = ("TELEGRAM_BOT_TOKEN", "X_AUTH_TOKEN", "X_CT0", "X_BEARER_TOKEN", "REDDIT_SESSION_COOKIE", "GITHUB_TOKEN")
BOT_URL_RE = re.compile(r"bot\d{5,}:[A-Za-z0-9_-]{20,}")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
PLACEHOLDER_RE = re.compile(r"(\.\.\.|your_|<|example|changeme|^123456:)", re.I)


# ------------------------------------------------------------------ small helpers
def flag(value, default=False):
    if value is None or not str(value).strip():
        return default
    return str(value).strip().lower() in TRUE


def parse_dotenv(text):
    """Same rules as the engines' own parser: KEY=VALUE, '#' comment lines, optional export/quotes."""
    out = {}
    for line in text.lstrip("\ufeff").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("export "):
            line = line[7:]
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        key, value = key.strip(), value.strip()
        if not key or not re.fullmatch(r"[A-Za-z0-9_]+", key):
            continue
        for q in ('"', "'"):
            if len(value) >= 2 and value.startswith(q) and value.endswith(q):
                value = value[1:-1]
                break
        out[key] = value
    return out


def load_env():
    """Fill os.environ from .env. Real (non-empty) variables win. Returns the file used, or None."""
    custom = os.environ.get("ENV_FILE", "").strip()
    candidates = [Path(custom)] if custom else [HERE / ".env", PANEL / ".env", Path(".env")]
    for path in candidates:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for k, v in parse_dotenv(text).items():
            if not os.environ.get(k, "").strip():
                os.environ[k] = v
        return path
    return None


class Redactor:
    def __init__(self):
        self.values = []

    def refresh(self, env):
        vals = set()
        for k, v in env.items():
            base = k[3:] if k.startswith("RD_") else k[3:] if k.startswith("XB_") else k
            if base in SECRET_KEYS and len(v.strip()) >= 8:
                vals.add(v.strip())
        self.values = sorted(vals, key=len, reverse=True)

    def __call__(self, text):
        text = BOT_URL_RE.sub("bot<redacted>", text)
        for v in self.values:
            if v in text:
                text = text.replace(v, "<redacted>")
        return text


redact = Redactor()


class RotatingFile:
    def __init__(self, path, limit=5 * 1024 * 1024):
        self.path, self.limit, self.fh = Path(path), limit, None
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.fh = open(self.path, "a", encoding="utf-8", errors="replace")
        except OSError:
            self.fh = None

    def write(self, line):
        if not self.fh:
            return
        try:
            if self.fh.tell() > self.limit:
                self.fh.close()
                os.replace(self.path, str(self.path) + ".1")
                self.fh = open(self.path, "a", encoding="utf-8", errors="replace")
            self.fh.write(line + "\n")
            self.fh.flush()
        except OSError:
            pass


LAUNCHER_LOG = None


def say(tag, msg, file=None):
    """One console line, secrets removed. `file` (a RotatingFile) gets a copy."""
    line = redact(msg.rstrip("\r\n"))
    with OUT_LOCK:
        print(f"[{tag}] {line}", flush=True)
    if file:
        file.write(f"[{tag}] {ANSI_RE.sub('', line)}")


def log(msg):
    say("launcher", f"{time.strftime('%H:%M:%S')} {msg}", LAUNCHER_LOG)


# ------------------------------------------------------------------ binaries
def search_dirs():
    return [HERE, HERE / "bin", PANEL, PANEL / "bin", Path("/usr/local/bin"), Path("/usr/bin")]


def find_bin(name, explicit=""):
    if explicit.strip():
        p = Path(explicit.strip())
        return p if p.is_file() else None
    for d in search_dirs():
        p = d / name
        if p.is_file():
            return p
    found = shutil.which(name)
    return Path(found) if found else None


def ensure_exec(path):
    """Panel file uploads usually drop the executable bit."""
    if path and not os.access(path, os.X_OK):
        try:
            path.chmod(path.stat().st_mode | 0o111)
            log(f"made {path} executable")
        except OSError as e:
            log(f"WARNING: {path} is not executable and chmod failed ({e}); run: chmod +x {path}")


# ------------------------------------------------------------------ planning
def split_list(value):
    return [x.strip() for x in (value or "").split(",") if x.strip()]


def norm_sub(name):
    name = name.strip().lstrip("/")
    return name[2:] if name.lower().startswith("r/") else name


def reddit_entries(env):
    """[(subreddit, chat_or_None)] from SUBREDDITS and SUBREDDIT_n_NAME slots."""
    out = []
    for item in split_list(env.get("SUBREDDITS")):
        name, _, chat = item.partition("=")
        out.append((norm_sub(name), chat.strip() or None))
    for i in range(1, 101):
        name = env.get(f"SUBREDDIT_{i}_NAME", "").strip()
        if name:
            out.append((norm_sub(name), env.get(f"SUBREDDIT_{i}_CHAT_ID", "").strip() or None))
    return out


def x_entries(env):
    out = []
    for item in split_list(env.get("X_ACCOUNTS")):
        name, _, chat = item.partition("=")
        out.append((name.strip().lstrip("@"), chat.strip() or None))
    return out


def prefixed_env(prefix, env):
    """Environment for one engine: shared settings, minus other-engine secrets, plus its own overrides."""
    child = {k: v for k, v in env.items() if not k.startswith(("RD_", "XB_"))}
    for shared_only_per_engine in ("STATE_PATH", "PORT", "TEMP_DIR", "TMPDIR"):
        child.pop(shared_only_per_engine, None)
    for k, v in env.items():
        if k.startswith(prefix) and v.strip():
            child[k[len(prefix):]] = v
    return child


class Plan:
    def __init__(self):
        self.errors, self.warnings = [], []
        self.engines = []  # Engine objects
        self.reddit_entries, self.x_entries = [], []
        self.helpers = {}


def make_plan():
    plan = Plan()
    env = dict(os.environ)
    redact.refresh(env)

    on_panel = PANEL.is_dir()
    base = PANEL if on_panel else HERE
    data_dir = Path(env.get("DATA_DIR", "").strip() or base / "data")
    log_dir = Path(env.get("LOG_DIR", "").strip() or base / "logs")
    temp_root = Path(env.get("TEMP_ROOT", "").strip() or base / "tmp")
    plan.data_dir, plan.log_dir = data_dir, log_dir

    token = env.get("TELEGRAM_BOT_TOKEN", "").strip()
    if not token:
        plan.errors.append("TELEGRAM_BOT_TOKEN is not set.")
    elif PLACEHOLDER_RE.search(token) or ":" not in token:
        plan.errors.append("TELEGRAM_BOT_TOKEN still looks like the placeholder from .env.example. Paste the real token from @BotFather.")

    reddit_env, x_env = prefixed_env("RD_", env), prefixed_env("XB_", env)
    r_entries, x_accts = reddit_entries(reddit_env), x_entries(x_env)
    want_reddit = flag(env.get("REDDIT_ENABLED"), True) and bool(r_entries)
    for_you = flag(x_env.get("FOR_YOU"), False)
    want_x = flag(env.get("X_ENABLED"), True) and (bool(x_accts) or for_you)

    # ---- Reddit engine
    if want_reddit:
        exe = find_bin("reddit-telegram-bot", env.get("REDDIT_BIN", ""))
        if not exe:
            plan.errors.append("Reddit is configured (SUBREDDITS) but the reddit-telegram-bot binary was not found next to launcher.py. "
                               "Upload it, or set REDDIT_ENABLED=false.")
        else:
            e = dict(reddit_env)
            e.pop("X_AUTH_TOKEN", None), e.pop("X_CT0", None), e.pop("X_BEARER_TOKEN", None), e.pop("GITHUB_TOKEN", None), e.pop("ADMIN_CODE", None)
            e.setdefault("STATE_PATH", str(data_dir / "seen_posts.json"))
            e.setdefault("LOG_PATH", str(log_dir / "bot.log"))
            e.setdefault("TEMP_DIR", str(temp_root / "reddit"))
            e.setdefault("HEALTH_ENABLED", "false")
            e.setdefault("SELF_PING_ENABLED", "false")
            e.setdefault("LIGHTPANDA_PORT", "9222")
            e.setdefault("LIGHTPANDA_DISABLE_TELEMETRY", "true")
            plan.engines.append(Engine("reddit", exe, e, check_args=["fetch-test", r_entries[0][0], "new"]))
            plan.reddit_entries = r_entries

    # ---- X engine
    if want_x:
        exe = find_bin("x-telegram-bot", env.get("X_BIN", ""))
        if not exe:
            plan.errors.append("X is configured (X_ACCOUNTS / FOR_YOU) but the x-telegram-bot binary was not found next to launcher.py. "
                               "Upload it, or set X_ENABLED=false.")
        else:
            e = dict(x_env)
            e.pop("REDDIT_SESSION_COOKIE", None)
            e.setdefault("STATE_PATH", str(data_dir / "x_seen.json"))
            e.setdefault("TMPDIR", str(temp_root / "x"))
            e.setdefault("SELF_PING_ENABLED", "false")
            e.setdefault("PORT", "0")  # this engine always opens a health port; 0 = any free one, never a clash
            e.setdefault("LIGHTPANDA_DISABLE_TELEMETRY", "true")
            r_port = (reddit_env.get("LIGHTPANDA_PORT") or "9222").strip()
            e.setdefault("BROWSER_PORT", "9223")
            if want_reddit and e["BROWSER_PORT"] == r_port:
                e["BROWSER_PORT"] = str(int(r_port) + 1) if r_port.isdigit() else "9223"
                plan.warnings.append(f"The X browser port clashed with the Reddit browser port {r_port}; X now uses {e['BROWSER_PORT']}.")
            if for_you and not (e.get("X_AUTH_TOKEN", "").strip() and e.get("X_CT0", "").strip()):
                plan.errors.append("FOR_YOU=true needs both X_AUTH_TOKEN and X_CT0 (cookie values from x.com).")
            if bool(e.get("X_AUTH_TOKEN", "").strip()) != bool(e.get("X_CT0", "").strip()):
                plan.errors.append("X account actions (block/like) need both X_AUTH_TOKEN and X_CT0 (or leave both empty to only block inside the bot).")
            plan.engines.append(Engine("x", exe, e, check_args=["check"], log_file=log_dir / "x.log"))
            plan.x_entries = x_accts

    # ---- helper binaries
    # The X For-you feed can use real Chrome instead of Lightpanda (XB_BROWSER_KIND=chromium + XB_BROWSER_BIN=...).
    x_chrome = for_you and (x_env.get("BROWSER_KIND") or "lightpanda").strip().lower() == "chromium"
    chrome_path = (x_env.get("BROWSER_BIN") or "").strip()
    chrome_found = None
    if x_chrome and any(e.tag == "x" for e in plan.engines):
        problem = ""
        if not chrome_path:
            problem = "XB_BROWSER_KIND=chromium needs XB_BROWSER_BIN=/path/to/chrome-headless-shell"
        elif not Path(chrome_path).is_file():
            problem = f"XB_BROWSER_BIN points to {chrome_path}, which does not exist"
        if problem:
            # A wrong X browser path must never stop Reddit: X falls back to Lightpanda and says so loudly.
            plan.warnings.append(f"X ERROR: {problem}. X falls back to Lightpanda, which cannot run X's JavaScript, so the For-you feed will probably not deliver. "
                                 f"Install Chrome once with: bash {HERE}/scripts/install-chrome.sh")
            x_chrome = False
            for eng in plan.engines:
                if eng.tag == "x":
                    eng.env["BROWSER_KIND"] = "lightpanda"
                    eng.env.pop("BROWSER_BIN", None)
        else:
            chrome_found = Path(chrome_path)
    # A Chrome path in BROWSER_BIN must never be taken for the Lightpanda binary that Reddit uses.
    lp_hint = env.get("LIGHTPANDA_BIN", "") or ("" if x_chrome else env.get("BROWSER_BIN", ""))
    lp = find_bin("lightpanda", lp_hint)
    plan.helpers = {"lightpanda": lp, "ffmpeg": find_bin("ffmpeg", env.get("FFMPEG_BIN", "")),
                    "ffprobe": find_bin("ffprobe", env.get("FFPROBE_BIN", ""))}
    if x_chrome and chrome_found:
        plan.helpers["chrome"] = chrome_found
    if lp:
        for eng in plan.engines:
            if eng.tag == "reddit" and not (eng.env.get("LIGHTPANDA_BIN") or "").strip():
                eng.env["LIGHTPANDA_BIN"] = str(lp)
            if eng.tag == "x" and not x_chrome and not ((eng.env.get("BROWSER_BIN") or eng.env.get("LIGHTPANDA_BIN") or "").strip()):
                eng.env["BROWSER_BIN"] = str(lp)
    else:
        x_needs_lp = for_you and not x_chrome and any(e.tag == "x" for e in plan.engines)
        needs = [n for n, on in (("Reddit", any(e.tag == "reddit" for e in plan.engines)),
                                 ("the X For-you feed", x_needs_lp)) if on]
        if needs:
            plan.errors.append("The lightpanda browser binary was not found (needed for " + " and ".join(needs) + "). "
                               "Upload it next to launcher.py or set LIGHTPANDA_BIN.")
    if plan.engines and not plan.helpers["ffmpeg"] and want_reddit:
        plan.warnings.append("ffmpeg/ffprobe not found: Reddit videos will have no audio and oversized images cannot be resized.")

    if not plan.engines and not plan.errors:
        plan.errors.append("Nothing to run. Set SUBREDDITS=... (Reddit) and/or X_ACCOUNTS=... / FOR_YOU=true (X) in .env.")

    plan.temp_root, plan.want_reddit, plan.want_x = temp_root, want_reddit, want_x
    plan.for_you = for_you
    plan.reddit_env, plan.x_env, plan.base_env = reddit_env, x_env, env
    return plan


def channels(entries, default):
    return {c or default for _, c in entries if (c or default)}


def print_plan(plan, env_file):
    env = plan.base_env
    default = env.get("DEFAULT_CHAT_ID", "").strip() or None
    log(f"Telegram forwarder {VERSION} (Python {sys.version.split()[0]})")
    log(f"settings: {env_file if env_file else 'environment only (no .env found)'}")
    if plan.want_reddit:
        n_sub, n_ch = len(plan.reddit_entries), len(channels(plan.reddit_entries, plan.reddit_env.get("DEFAULT_CHAT_ID", "").strip() or default))
        log(f"Reddit : {n_sub} subreddit(s) -> {n_ch} channel(s), every {plan.reddit_env.get('POLL_INTERVAL_SECS', '900')}s")
    if plan.want_x:
        xd = plan.x_env.get("DEFAULT_CHAT_ID", "").strip() or default
        n_ch = len(channels(plan.x_entries, xd) | ({plan.x_env.get('FOR_YOU_CHAT_ID', '').strip() or xd} if plan.for_you else set()))
        every = plan.x_env.get("POLL_INTERVAL_SECS") or ("600" if plan.for_you else "300")
        log(f"X      : {len(plan.x_entries)} account(s){' + For-you feed' if plan.for_you else ''} -> {n_ch} channel(s), every {every}s")
        code = (plan.x_env.get("ADMIN_CODE") or "").strip()
        if code.lower() in ("off", "disabled"):
            log("X admin: disabled")
        elif code:
            log(f"X admin: ADMIN_CODE={code} (send /help to the bot in a private chat)")
        else:
            log("X admin: random 6-word ADMIN_CODE will be printed by the X engine below")
    for name, p in plan.helpers.items():
        log(f"helper : {name} {'found at ' + str(p) if p else 'not found'}")
    log(f"data   : {plan.data_dir}")
    for w in plan.warnings:
        log(f"WARNING: {w}")


# ------------------------------------------------------------------ engines
class Engine:
    QUICK_SECS = 30     # a run shorter than this counts as a startup failure
    MAX_QUICK = 5       # give up after this many in a row

    def __init__(self, name, exe, env, check_args, log_file=None):
        self.tag, self.exe, self.env, self.check_args = name, exe, env, check_args
        self.file = RotatingFile(log_file) if log_file else None
        self.proc = None
        self.gave_up = False

    def spawn(self, args):
        return subprocess.Popen([str(self.exe)] + args, cwd=str(HERE), env=self.env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, bufsize=0, start_new_session=True)

    def pump(self, proc):
        for raw in iter(proc.stdout.readline, b""):
            say(self.tag, raw.decode("utf-8", "replace"), self.file)

    def prepare_dirs(self):
        for key in ("STATE_PATH", "LOG_PATH"):
            if self.env.get(key):
                Path(self.env[key]).parent.mkdir(parents=True, exist_ok=True)
        for key in ("TEMP_DIR", "TMPDIR"):
            if self.env.get(key):
                Path(self.env[key]).mkdir(parents=True, exist_ok=True)

    def run(self):
        quick = 0
        while not STOP.is_set():
            started = time.monotonic()
            try:
                self.proc = self.spawn([])
            except OSError as e:
                say(self.tag, f"cannot start {self.exe}: {e}. Wrong CPU/OS build or missing glibc? Rebuild with the Altare build workflow.", self.file)
                self.gave_up = True
                return
            self.pump(self.proc)
            rc = self.proc.wait()
            ran = time.monotonic() - started
            if STOP.is_set():
                return
            hint = ""
            if rc == -9:
                hint = " (killed: probably out of memory; stop other servers, or set BROWSER_IDLE_SHUTDOWN=true)"
            elif rc == 70:
                hint = " (watchdog restart)"
            elif rc in (126, 127):
                hint = " (cannot execute the binary)"
            quick = quick + 1 if (ran < self.QUICK_SECS and rc != 70) else 0
            if quick >= self.MAX_QUICK:
                say(self.tag, f"exited with code {rc} {self.MAX_QUICK} times in a row within {self.QUICK_SECS}s each. Giving up: fix the settings above and restart.", self.file)
                self.gave_up = True
                return
            delay = 2 if rc == 70 else min(300, 5 * 2 ** quick)
            say(self.tag, f"exited with code {rc} after {ran:.0f}s{hint}; restarting in {delay}s", self.file)
            STOP.wait(delay)

    def stop(self, grace=20):
        p = self.proc
        if not p or p.poll() is not None:
            return
        try:
            os.killpg(p.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError, OSError):
            p.terminate()
        try:
            p.wait(grace)
        except subprocess.TimeoutExpired:
            say(self.tag, f"did not stop within {grace}s, killing it", self.file)
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError, OSError):
                p.kill()

    def check(self, timeout=240):
        """Run the engine's self-test subcommand once, streaming its output."""
        self.prepare_dirs()
        try:
            proc = self.spawn(self.check_args)
        except OSError as e:
            say(self.tag, f"cannot start {self.exe}: {e}")
            return 1
        t = threading.Thread(target=self.pump, args=(proc,), daemon=True)
        t.start()
        try:
            rc = proc.wait(timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            say(self.tag, f"check timed out after {timeout}s")
            rc = 124
        t.join(2)
        return rc


# ------------------------------------------------------------------ main
def on_signal(signum, _frame):
    USER_STOP.set()
    STOP.set()


def watch_stdin():
    """Panels often implement 'Stop' by typing a command into the console."""
    try:
        for line in sys.stdin:
            if line.strip().lower() in ("stop", "exit", "quit", "shutdown"):
                USER_STOP.set()
                STOP.set()
                return
    except Exception:
        return


def stagger(delay):
    def go(engine):
        if STOP.wait(delay):
            return
        engine.run()
    return go


def main(argv):
    global LAUNCHER_LOG
    os.chdir(HERE)
    command = argv[1] if len(argv) > 1 else "run"
    if command not in ("run", "check"):
        print("usage: python3 launcher.py [run|check]")
        return 2

    env_file = load_env()
    plan = make_plan()
    LAUNCHER_LOG = RotatingFile(plan.log_dir / "launcher.log", 2 * 1024 * 1024)
    print_plan(plan, env_file)

    for helper in plan.helpers.values():
        ensure_exec(helper)
    for eng in plan.engines:
        ensure_exec(eng.exe)
        try:
            eng.prepare_dirs()
        except OSError as e:
            plan.errors.append(f"cannot create a data/temp directory for {eng.tag}: {e}")

    if plan.errors:
        for e in plan.errors:
            log(f"ERROR: {e}")
        if command == "run":
            time.sleep(float(plan.base_env.get("ERROR_EXIT_DELAY_SECS", "20") or 0))  # slow down panel restart loops
        return 2

    if command == "check":
        worst = 0
        for eng in plan.engines:
            log(f"checking {eng.tag}: {' '.join(eng.check_args)}")
            rc = eng.check()
            log(f"{eng.tag} check {'passed' if rc == 0 else f'FAILED (exit {rc})'}")
            worst = worst or rc
        log("Nothing was sent to Telegram." if worst == 0 else "Some checks failed. See the messages above.")
        return 1 if worst else 0

    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)
    if hasattr(signal, "SIGHUP"):
        signal.signal(signal.SIGHUP, on_signal)
    threading.Thread(target=watch_stdin, daemon=True).start()

    gap = float(plan.base_env.get("START_STAGGER_SECS", "10") or 10)
    for i, eng in enumerate(plan.engines):
        threading.Thread(target=stagger(gap * i), args=(eng,), daemon=True, name=f"start-{eng.tag}").start()

    # engines are driven by the stagger threads; wait until all gave up or we are told to stop
    time.sleep(0.2)
    while not STOP.is_set():
        if all(e.gave_up for e in plan.engines):
            break
        STOP.wait(1)

    STOP.set()
    log("stopping..." if USER_STOP.is_set() else "all engines stopped; exiting so the panel can restart us")
    for eng in plan.engines:
        eng.stop()
    log("bye")
    return 0 if USER_STOP.is_set() else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
