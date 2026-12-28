"""QuestStub core logic (no GUI).

Everything that touches the disk, the network or processes lives here so it
can be unit-tested. The game list comes from the network, so every name in it
is treated as untrusted input: nothing is ever written outside games/<id>/.
"""
from __future__ import annotations

import gzip
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass, field
from pathlib import Path

DEBUG = os.environ.get("QUESTSTUB_DEBUG") == "1"


def _dbg(msg: str) -> None:
    if DEBUG:
        print(f"[QUESTSTUB_DEBUG] {msg}", file=sys.stderr, flush=True)


DETECTABLE_URL = "https://discord.com/api/applications/detectable"
CACHE_TTL = 24 * 3600
PARSED_CACHE_VERSION = 2
DEFAULT_TIMEOUT = (5.0, 15.0)  # (connect, read) seconds
MAX_PAYLOAD_BYTES = 60_000_000
ID_RE = re.compile(r"\d{5,25}")
MAX_PATH_LEN = 240  # stay under the classic Windows MAX_PATH (260)

_ILLEGAL = re.compile(r'[<>:"|?*\x00-\x1f]')
_RESERVED = {"con", "prn", "aux", "nul",
             *(f"com{i}" for i in range(1, 10)),
             *(f"lpt{i}" for i in range(1, 10))}


class StubError(Exception):
    """A problem the user should see (bad name, file in use, ...)."""


# --------------------------------------------------------------------------
# exe name -> safe path segments
# --------------------------------------------------------------------------
def split_exe_name(name: str) -> list[str]:
    """Turn a detectable-list executable name into safe path segments.

    Discord writes names like "win64/gmod.exe" (the path must end like this)
    or ">hl2.exe" (a leading ">" means match on the file name only).
    Raises StubError for anything that is not a plain relative .exe path.
    """
    if not isinstance(name, str):
        raise StubError("executable name is not text")
    n = name.strip()
    if n.startswith(">"):
        n = n[1:]
    n = n.replace("\\", "/")
    parts = [p for p in n.split("/") if p not in ("", ".")]
    if not parts:
        raise StubError("empty executable name")
    for p in parts:
        if p == "..":
            raise StubError(f"path traversal in {name!r}")
        if _ILLEGAL.search(p):
            raise StubError(f"illegal character in {name!r}")
        if p != p.rstrip(" ."):
            raise StubError(f"trailing space or dot in {name!r}")
        if len(p) > 100:
            raise StubError(f"segment too long in {name!r}")
        if p.split(".")[0].lower() in _RESERVED:
            raise StubError(f"reserved Windows name in {name!r}")
    if not parts[-1].lower().endswith(".exe"):
        raise StubError(f"not an .exe: {name!r}")
    return parts


def stub_target(games_dir: Path | str, app_id: str, exe_name: str) -> Path:
    """Where the stub for (app_id, exe_name) will live. Always inside games/<id>/."""
    app_id = str(app_id)
    if not ID_RE.fullmatch(app_id):
        raise StubError(f"bad application id {app_id!r}")
    segs = split_exe_name(exe_name)
    base = Path(games_dir) / app_id
    target = base.joinpath(*segs)
    resolved = target.resolve()
    if len(str(resolved)) > MAX_PATH_LEN:
        raise StubError("path too long; move QuestStub to a shorter folder")
    try:
        resolved.relative_to(base.resolve())
    except ValueError:
        raise StubError(f"{exe_name!r} would escape its folder") from None
    return target


def sha256_file(path: Path | str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 16), b""):
            h.update(chunk)
    return h.hexdigest()


# --------------------------------------------------------------------------
# game list
# --------------------------------------------------------------------------
def default_exe_name(game_name: str) -> str:
    """Return a safe fallback .exe filename derived from a game name."""
    cleaned = re.sub(r"[^A-Za-z0-9_-]+", "", game_name or "")[:40]
    candidate = f"{cleaned or 'game'}.exe"
    try:
        split_exe_name(candidate)
        return candidate
    except StubError:
        return "game.exe"


def parse_games(data, include_no_exe: bool = False) -> list[dict]:
    """Reduce the raw detectable list to [{id, name, aliases, exes}]."""
    if not isinstance(data, list):
        raise ValueError("game list is not a JSON array")
    out, seen = [], set()
    for g in data:
        if not isinstance(g, dict):
            continue
        gid = str(g.get("id", ""))
        name = g.get("name")
        if not ID_RE.fullmatch(gid) or not isinstance(name, str) or gid in seen:
            continue
        exes = []
        for e in g.get("executables") or []:
            if not (isinstance(e, dict) and e.get("os") == "win32"):
                continue
            try:
                split_exe_name(e.get("name"))
            except StubError:
                continue
            exes.append({"name": e["name"], "is_launcher": bool(e.get("is_launcher"))})
        if not exes and not include_no_exe:
            continue
        aliases = [a for a in (g.get("aliases") or []) if isinstance(a, str)]
        seen.add(gid)
        out.append({"id": gid, "name": name, "aliases": aliases, "exes": exes})
    out.sort(key=lambda g: g["name"].lower())
    return out


def parsed_cache_path(cache_path: Path | str) -> Path:
    p = Path(cache_path)
    return p.with_name(f"{p.stem}-parsed.json")


def meta_cache_path(cache_path: Path | str) -> Path:
    p = Path(cache_path)
    return p.with_name(f"{p.stem}-meta.json")


def _atomic_write_bytes(path: Path, data: bytes) -> None:
    """Write bytes to a sibling temp file then atomically replace target."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        os.replace(tmp, path)
    except Exception:
        try:
            tmp.unlink()
        except OSError:
            pass
        raise


def _read_meta(meta_path: Path) -> dict:
    try:
        data = json.loads(meta_path.read_bytes())
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def _write_meta(meta_path: Path, *, etag: str | None, last_modified: str | None, fetched_at: float) -> None:
    payload = {
        "etag": etag,
        "last_modified": last_modified,
        "fetched_at": float(fetched_at),
    }
    _atomic_write_bytes(meta_path, json.dumps(payload, separators=(",", ":")).encode("utf-8"))


def _write_parsed(parsed_path: Path, raw_stat: os.stat_result, games: list[dict]) -> None:
    payload = {
        "v": PARSED_CACHE_VERSION,
        "raw_size": raw_stat.st_size,
        "raw_mtime_ns": raw_stat.st_mtime_ns,
        "games": games,
    }
    raw = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    _atomic_write_bytes(parsed_path, raw)


def _load_parsed_cache(parsed_path: Path, raw_stat: os.stat_result) -> list[dict] | None:
    if not parsed_path.is_file():
        return None
    try:
        t0 = time.perf_counter()
        raw = parsed_path.read_bytes()
        obj = json.loads(raw)
        if not (
            isinstance(obj, dict)
            and obj.get("v") == PARSED_CACHE_VERSION
            and obj.get("raw_size") == raw_stat.st_size
            and obj.get("raw_mtime_ns") == raw_stat.st_mtime_ns
        ):
            return None
        games = obj.get("games")
        if not isinstance(games, list) or not games:
            return None
        _dbg(f"load_parsed_cache size={len(raw)}B elapsed={(time.perf_counter() - t0) * 1000:.1f}ms games={len(games)}")
        return games
    except Exception:
        return None


def load_cached_games(
    cache_path: Path | str, *, now=time.time, include_no_exe: bool = True
) -> tuple[list[dict], float] | None:
    """Return (games, age_seconds) from parsed or raw cache, or None if missing/corrupt."""
    cache_path = Path(cache_path)
    if not cache_path.is_file():
        return None
    try:
        st = cache_path.stat()
    except OSError:
        return None

    parsed_path = parsed_cache_path(cache_path)
    games = _load_parsed_cache(parsed_path, st) if include_no_exe else None
    if games is None:
        try:
            games = load_game_file(cache_path, include_no_exe=include_no_exe)
        except Exception as e:
            _dbg(f"cache_corrupt path={cache_path} err={e!r}")
            return None
        if include_no_exe:
            try:
                _write_parsed(parsed_path, st, games)
            except OSError as e:
                _dbg(f"write_parsed_failed err={e!r}")

    meta = _read_meta(meta_cache_path(cache_path))
    fetched_at = meta.get("fetched_at")
    if isinstance(fetched_at, (int, float)) and st.st_mtime <= float(fetched_at) + 5.0:
        ts = float(fetched_at)
    else:
        ts = st.st_mtime
    age = max(0.0, float(now()) - ts)
    return games, age


def _split_timeout(timeout: float | tuple[float, float]) -> tuple[float, float]:
    if isinstance(timeout, (tuple, list)):
        return float(timeout[0]), float(timeout[1])
    return float(timeout), float(timeout)


def _open_url(urlopen, req, timeout: float):
    if hasattr(urlopen, "open") and not callable(urlopen):
        return urlopen.open(req, timeout=timeout)
    return urlopen(req, timeout=timeout)


def _decompress_if_gzip(raw: bytes, headers) -> bytes:
    ce = (headers.get("Content-Encoding") or "").lower() if headers else ""
    tokens = [tok.strip() for tok in ce.split(",") if tok.strip()]
    if "gzip" in tokens:
        return gzip.decompress(raw)
    return raw


def _handle_304(
    meta_path: Path, meta: dict, resp_headers, cached_games: list[dict], now_fn
) -> tuple[list[dict], str]:
    etag = (resp_headers.get("ETag") if resp_headers else None) or meta.get("etag")
    lm = (resp_headers.get("Last-Modified") if resp_headers else None) or meta.get("last_modified")
    _write_meta(meta_path, etag=etag, last_modified=lm, fetched_at=now_fn())
    return cached_games, "not_modified"


def refresh_game_list(
    cache_path: Path | str,
    url: str = DETECTABLE_URL,
    timeout: float | tuple[float, float] = DEFAULT_TIMEOUT,
    *,
    cached: tuple[list[dict], float] | None = None,
    urlopen=urllib.request.urlopen,
    now=time.time,
) -> tuple[list[dict], str]:
    """Fetch from Discord (using conditional headers if cached is provided).

    Updates raw, parsed, and meta caches atomically on 200; updates meta timestamp
    on 304. Raises on network/parse failure without falling back to stale cache.
    """
    cache_path = Path(cache_path)
    parsed_path = parsed_cache_path(cache_path)
    meta_path = meta_cache_path(cache_path)

    meta = _read_meta(meta_path) if cached is not None else {}
    # If the raw cache file was replaced manually after meta was written, drop stale validators.
    if cached is not None and meta:
        try:
            st = cache_path.stat()
            fetched_at = meta.get("fetched_at")
            if isinstance(fetched_at, (int, float)) and st.st_mtime > float(fetched_at) + 5.0:
                meta = {}
        except OSError:
            meta = {}

    headers = {
        "User-Agent": "QuestStub/1.0",
        "Accept-Encoding": "gzip",
    }
    if cached is not None:
        if meta.get("etag"):
            headers["If-None-Match"] = str(meta["etag"])
        if meta.get("last_modified"):
            headers["If-Modified-Since"] = str(meta["last_modified"])

    connect_t, read_t = _split_timeout(timeout)
    t0 = time.perf_counter()
    req = urllib.request.Request(url, headers=headers)
    try:
        r = _open_url(urlopen, req, timeout=connect_t)
    except urllib.error.HTTPError as e:
        try:
            if e.code == 304 and cached is not None:
                _dbg(f"http_304 elapsed={(time.perf_counter() - t0) * 1000:.1f}ms")
                return _handle_304(meta_path, meta, getattr(e, "headers", None), cached[0], now)
            raise
        finally:
            close = getattr(e, "close", None)
            if callable(close):
                close()

    try:
        t_conn = time.perf_counter()
        status = getattr(r, "status", 200)
        resp_headers = getattr(r, "headers", None)
        if status == 304 and cached is not None:
            _dbg(f"http_304 connect={(t_conn - t0) * 1000:.1f}ms")
            return _handle_304(meta_path, meta, resp_headers, cached[0], now)

        sock = getattr(getattr(getattr(r, "fp", None), "raw", None), "_sock", None)
        if sock is not None and hasattr(sock, "settimeout"):
            sock.settimeout(read_t)

        wire = r.read(MAX_PAYLOAD_BYTES + 1)
        if len(wire) > MAX_PAYLOAD_BYTES:
            raise ValueError("response exceeds maximum allowed size")
        t_dl = time.perf_counter()
    finally:
        close = getattr(r, "close", None)
        if callable(close):
            close()

    raw = _decompress_if_gzip(wire, resp_headers)
    t_decomp = time.perf_counter()
    data = json.loads(raw)
    t_json = time.perf_counter()
    games = parse_games(data, include_no_exe=True)
    t_parse = time.perf_counter()
    if not games:
        raise ValueError("no usable games found in response")

    _atomic_write_bytes(cache_path, raw)
    st = cache_path.stat()
    _write_parsed(parsed_path, st, games)
    etag = resp_headers.get("ETag") if resp_headers else None
    lm = resp_headers.get("Last-Modified") if resp_headers else None
    _write_meta(meta_path, etag=etag, last_modified=lm, fetched_at=now())
    t_save = time.perf_counter()
    _dbg(
        f"http_200 connect={(t_conn - t0) * 1000:.1f}ms "
        f"read={(t_dl - t_conn) * 1000:.1f}ms "
        f"gunzip={(t_decomp - t_dl) * 1000:.1f}ms "
        f"wire={len(wire)}B raw={len(raw)}B "
        f"json_loads={(t_json - t_decomp) * 1000:.1f}ms "
        f"parse_games={(t_parse - t_json) * 1000:.1f}ms "
        f"save={(t_save - t_parse) * 1000:.1f}ms "
        f"win_games={len(games)}"
    )
    return games, "discord"


def load_game_list(
    cache_path: Path | str,
    url: str = DETECTABLE_URL,
    timeout: float | tuple[float, float] = DEFAULT_TIMEOUT,
    *,
    force: bool = False,
    max_age: float = CACHE_TTL,
    urlopen=urllib.request.urlopen,
    now=time.time,
) -> tuple[list[dict], str]:
    """Load the detectable game list using cache-first + conditional gzipped HTTP.

    Returns (games, source) where source is "cache", "not_modified", or "discord".
    """
    cache_path = Path(cache_path)
    cached = load_cached_games(cache_path, now=now)
    if cached is not None and not force:
        games, age = cached
        if age < max_age:
            _dbg(f"cache_fresh age={age:.1f}s win_games={len(games)}")
            return games, "cache"

    try:
        return refresh_game_list(
            cache_path,
            url=url,
            timeout=timeout,
            cached=cached,
            urlopen=urlopen,
            now=now,
        )
    except Exception as e:  # network down, blocked, bad JSON ...
        _dbg(f"http_failed err={e!r}")
        if cached is not None:
            return cached[0], "cache"
        raise RuntimeError(
            f"Could not download the game list ({e}). "
            f"Open {url} in a browser, save the page as {cache_path.name} next to the "
            f"app, then press Reload (or use Load file...)."
        ) from e


def load_game_file(path: Path | str, *, include_no_exe: bool = True) -> list[dict]:
    t0 = time.perf_counter()
    with open(path, "rb") as f:
        raw = f.read()
    t_read = time.perf_counter()
    data = json.loads(raw)
    t_json = time.perf_counter()
    games = parse_games(data, include_no_exe=include_no_exe)
    t_parse = time.perf_counter()
    _dbg(
        f"load_game_file read={(t_read - t0) * 1000:.1f}ms "
        f"payload={len(raw)}B "
        f"json_loads={(t_json - t_read) * 1000:.1f}ms "
        f"parse_games={(t_parse - t_json) * 1000:.1f}ms "
        f"games={len(games)}"
    )
    if not games:
        raise ValueError("no usable games found in that file")
    return games


def search(games: list[dict], query: str, limit: int = 300) -> list[dict]:
    q = query.strip().lower()
    if not q:
        return games[:limit]
    if q.isdigit():
        hits = [g for g in games if g["id"].startswith(q)]
    else:
        hits = [g for g in games
                if q in g["name"].lower() or any(q in a.lower() for a in g["aliases"])]
        hits.sort(key=lambda g: (not g["name"].lower().startswith(q), g["name"].lower()))
    return hits[:limit]


def find_by_id(games: list[dict], app_id: str) -> dict | None:
    app_id = app_id.strip()
    for g in games:
        if g["id"] == app_id:
            return g
    return None


# --------------------------------------------------------------------------
# running stubs
# --------------------------------------------------------------------------
@dataclass
class Session:
    key: str
    game_id: str
    game_name: str
    exe_name: str
    target: Path
    proc: object
    started: float = field(default_factory=time.monotonic)

    @property
    def elapsed(self) -> int:
        return int(time.monotonic() - self.started)


class Runner:
    def __init__(self, games_dir: Path | str, stub_path: Path | str, popen=subprocess.Popen):
        self.games_dir = Path(games_dir)
        self.stub_path = Path(stub_path)
        self._popen = popen
        self.running: dict[str, Session] = {}

    @staticmethod
    def key(game_id: str, exe_name: str) -> str:
        return f"{game_id}|{'/'.join(split_exe_name(exe_name)).lower()}"

    def start(self, game_id: str, game_name: str, exe_name: str) -> Session:
        k = self.key(game_id, exe_name)
        live = self.running.get(k)
        if live and live.proc.poll() is None:
            raise StubError("that executable is already running")
        if not self.stub_path.is_file():
            raise StubError(f"stub.exe not found at {self.stub_path}")
        target = stub_target(self.games_dir, game_id, exe_name)
        target.parent.mkdir(parents=True, exist_ok=True)
        try:
            if not target.exists() or sha256_file(target) != sha256_file(self.stub_path):
                shutil.copyfile(self.stub_path, target)
        except OSError as e:
            raise StubError(f"could not write {target}: {e}") from e
        title = (game_name or "Game")[:150]
        try:
            proc = self._popen([str(target), "--title", title], cwd=str(target.parent))
        except OSError as e:
            raise StubError(f"could not start {target.name}: {e}") from e
        s = Session(k, str(game_id), game_name, exe_name, target, proc)
        self.running[k] = s
        return s

    def reap(self) -> list[Session]:
        """Forget stubs that exited by themselves (window closed, killed...)."""
        done = [s for s in self.running.values() if s.proc.poll() is not None]
        for s in done:
            del self.running[s.key]
        return done

    def stop(self, key: str) -> bool:
        s = self.running.pop(key, None)
        if s is None:
            return False
        if s.proc.poll() is None:
            s.proc.terminate()
            try:
                s.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                s.proc.kill()
                s.proc.wait(timeout=3)
        return True

    def stop_all(self) -> int:
        n = 0
        for k in list(self.running):
            n += bool(self.stop(k))
        return n

    def cleanup(self) -> tuple[list[str], list[str]]:
        """Delete games/<id>/ folders that have no running stub. -> (removed, errors)."""
        removed, errors = [], []
        if not self.games_dir.is_dir():
            return removed, errors
        busy = {s.game_id for s in self.running.values()}
        for d in sorted(self.games_dir.iterdir()):
            if not (d.is_dir() and not d.is_symlink() and ID_RE.fullmatch(d.name)):
                continue
            if d.name in busy:
                continue
            try:
                shutil.rmtree(d)
                removed.append(d.name)
            except OSError as e:
                errors.append(f"{d.name}: {e}")
        return removed, errors


# --------------------------------------------------------------------------
# local Discord RPC IPC (for games without a registered Windows .exe)
# --------------------------------------------------------------------------
def _read_exact(pipe, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = pipe.read(n - len(buf))
        if not chunk:
            raise EOFError("Discord IPC pipe closed")
        buf.extend(chunk)
    return bytes(buf)


def _ipc_send(pipe, op: int, payload: dict) -> None:
    data = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    pipe.write(struct.pack("<II", op, len(data)) + data)
    pipe.flush()


def _ipc_recv(pipe) -> tuple[int, dict]:
    op, length = struct.unpack("<II", _read_exact(pipe, 8))
    if length > 1_000_000:
        raise ValueError("Discord IPC frame too large")
    body = _read_exact(pipe, length)
    return op, json.loads(body.decode("utf-8"))


class DiscordRPC:
    """Manage a single local Discord Rich Presence connection over discord-ipc."""

    def __init__(self, pipe_opener=None):
        self._pipe_opener = pipe_opener or (lambda path: open(path, "r+b", buffering=0))
        self._pipe = None
        self.game_id: str | None = None
        self.game_name: str | None = None
        self.started: float = 0.0

    @property
    def active(self) -> bool:
        return self._pipe is not None

    @property
    def elapsed(self) -> int:
        return int(time.monotonic() - self.started) if self.active else 0

    def start(self, game_id: str, game_name: str) -> None:
        game_id = str(game_id).strip()
        if not ID_RE.fullmatch(game_id):
            raise StubError(f"bad application id {game_id!r}")
        self.stop()

        pipe = None
        last_err: Exception | None = None
        for i in range(10):
            pipe_path = rf"\\.\pipe\discord-ipc-{i}"
            try:
                pipe = self._pipe_opener(pipe_path)
                break
            except OSError as e:
                last_err = e
        if pipe is None:
            raise StubError(
                f"Discord is not running or IPC pipe unavailable ({last_err})."
            )

        try:
            _ipc_send(pipe, 0, {"v": 1, "client_id": game_id})
            _, hs = _ipc_recv(pipe)
            if hs.get("evt") == "ERROR":
                msg = (hs.get("data") or {}).get("message") or "handshake rejected"
                raise StubError(f"Discord RPC error: {msg}")
            _ipc_send(
                pipe,
                1,
                {
                    "cmd": "SET_ACTIVITY",
                    "args": {
                        "pid": os.getpid(),
                        "activity": {"timestamps": {"start": int(time.time())}},
                    },
                    "nonce": str(uuid.uuid4()),
                },
            )
            _, resp = _ipc_recv(pipe)
            if resp.get("evt") == "ERROR":
                msg = (resp.get("data") or {}).get("message") or "activity rejected"
                raise StubError(f"Discord RPC error: {msg}")
        except Exception as e:
            try:
                pipe.close()
            except Exception:
                pass
            if isinstance(e, StubError):
                raise
            raise StubError(f"Discord RPC failed: {e}") from e

        self._pipe = pipe
        self.game_id = game_id
        self.game_name = game_name
        self.started = time.monotonic()

    def stop(self) -> bool:
        pipe = self._pipe
        self._pipe = None
        self.game_id = None
        self.game_name = None
        self.started = 0.0
        if pipe is None:
            return False
        try:
            pipe.close()
        except OSError:
            pass
        return True
