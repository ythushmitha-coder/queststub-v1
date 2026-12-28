import gzip, io, json, os, struct, sys, tempfile, unittest, urllib.error
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import core
from core import StubError


class FakeProc:
    def __init__(self): self.alive = True; self.killed = False
    def poll(self): return None if self.alive else 0
    def terminate(self): self.alive = False
    def kill(self): self.alive = False; self.killed = True
    def wait(self, timeout=None): return 0


class SplitNames(unittest.TestCase):
    def test_ok(self):
        self.assertEqual(core.split_exe_name("overwatch.exe"), ["overwatch.exe"])
        self.assertEqual(core.split_exe_name("win64/gmod.exe"), ["win64", "gmod.exe"])
        self.assertEqual(core.split_exe_name(">hl2.exe"), ["hl2.exe"])
        self.assertEqual(core.split_exe_name("_retail_/wow.exe"), ["_retail_", "wow.exe"])
        self.assertEqual(core.split_exe_name("a\\b\\c.EXE"), ["a", "b", "c.EXE"])

    def test_rejected(self):
        for bad in ["../evil.exe", "a/../../evil.exe", "C:/x.exe", "con.exe", "NUL.exe",
                    "a/aux/b.exe", "tool.dll", "", "   ", "x?.exe", 'q".exe',
                    "dir./a.exe", "dir /a.exe", "x" * 150 + ".exe", None, 5]:
            with self.assertRaises(StubError, msg=repr(bad)):
                core.split_exe_name(bad)


class Targets(unittest.TestCase):
    def test_inside_games_dir(self):
        with tempfile.TemporaryDirectory() as d:
            t = core.stub_target(d, "356875221078245376", "win64/gmod.exe")
            self.assertTrue(str(t).startswith(str(Path(d) / "356875221078245376")))
    def test_bad_ids(self):
        with tempfile.TemporaryDirectory() as d:
            for bad in ["../x", "12", "abc", "1" * 40, ""]:
                with self.assertRaises(StubError):
                    core.stub_target(d, bad, "a.exe")


class Parse(unittest.TestCase):
    DATA = [
        {"id": "111111111", "name": "Beta", "aliases": ["Bee"], "executables": [
            {"name": "beta.exe", "os": "win32", "is_launcher": False},
            {"name": "beta", "os": "linux"}]},
        {"id": "222222222", "name": "alpha", "executables": [{"name": "../x.exe", "os": "win32"}]},
        {"id": "333333333", "name": "Gamma", "executables": [{"name": "g.exe", "os": "win32", "is_launcher": True}]},
        {"id": "333333333", "name": "dup", "executables": [{"name": "d.exe", "os": "win32"}]},
        {"id": "bad", "name": "x", "executables": [{"name": "x.exe", "os": "win32"}]},
        "junk", {"id": "444444444", "name": 5},
    ]
    def test_parse(self):
        g = core.parse_games(self.DATA)
        self.assertEqual([x["name"] for x in g], ["Beta", "Gamma"])
        self.assertEqual(g[0]["exes"], [{"name": "beta.exe", "is_launcher": False}])
        self.assertTrue(g[1]["exes"][0]["is_launcher"])
    def test_not_a_list(self):
        with self.assertRaises(ValueError):
            core.parse_games({"a": 1})
    def test_search_and_find(self):
        g = core.parse_games(self.DATA)
        self.assertEqual([x["name"] for x in core.search(g, "bee")], ["Beta"])
        self.assertEqual([x["name"] for x in core.search(g, "gam")], ["Gamma"])
        self.assertEqual([x["id"] for x in core.search(g, "3333")], ["333333333"])
        self.assertEqual(len(core.search(g, "")), 2)
        self.assertEqual(core.find_by_id(g, " 111111111 ")["name"], "Beta")
        self.assertIsNone(core.find_by_id(g, "999999999"))


class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.stub = self.root / "stub.exe"
        self.stub.write_bytes(b"MZ-fake-stub")
        self.procs = []
        def popen(args, cwd=None):
            p = FakeProc(); p.args = args; p.cwd = cwd; self.procs.append(p); return p
        self.r = core.Runner(self.root / "games", self.stub, popen=popen)
    def tearDown(self): self.tmp.cleanup()

    def test_start_copies_and_launches(self):
        s = self.r.start("356875221078245376", "Some Game", "win64/some.exe")
        self.assertEqual(s.target.read_bytes(), b"MZ-fake-stub")
        self.assertEqual(self.procs[0].args[1:], ["--title", "Some Game"])
        self.assertEqual(Path(self.procs[0].cwd), s.target.parent)

    def test_duplicate_refused_then_allowed_after_stop(self):
        self.r.start("111111111", "G", "g.exe")
        with self.assertRaises(StubError): self.r.start("111111111", "G", "G.EXE")
        self.assertTrue(self.r.stop(next(iter(self.r.running))))
        self.r.start("111111111", "G", "g.exe")

    def test_missing_stub(self):
        self.stub.unlink()
        with self.assertRaises(StubError): self.r.start("111111111", "G", "g.exe")

    def test_reap(self):
        self.r.start("111111111", "G", "g.exe")
        self.procs[0].alive = False
        self.assertEqual(len(self.r.reap()), 1)
        self.assertEqual(self.r.running, {})

    def test_cleanup_only_removes_idle_numeric_folders(self):
        self.r.start("111111111", "A", "a.exe")
        self.r.start("222222222", "B", "b.exe")
        (self.root / "games" / "notes").mkdir()           # not an id: must survive
        (self.root / "games" / "readme.txt").write_text("x")
        self.r.stop(self.r.key("222222222", "b.exe"))
        removed, errors = self.r.cleanup()
        self.assertEqual(removed, ["222222222"]); self.assertEqual(errors, [])
        g = self.root / "games"
        self.assertTrue((g / "111111111").exists())
        self.assertTrue((g / "notes").exists() and (g / "readme.txt").exists())
        self.assertFalse((g / "222222222").exists())

    def test_stop_all(self):
        self.r.start("111111111", "A", "a.exe"); self.r.start("222222222", "B", "b.exe")
        self.assertEqual(self.r.stop_all(), 2); self.assertEqual(self.r.running, {})


class FakeResponse:
    def __init__(self, body: bytes, status: int = 200, headers: dict | None = None):
        self._body = body
        self.status = status
        self.headers = headers or {}
        self.closed = False

    def read(self, n: int = -1) -> bytes:
        return self._body if n < 0 else self._body[:n]

    def close(self):
        self.closed = True


class GameListCacheTests(unittest.TestCase):
    RAW_V1 = json.dumps([
        {"id": "111111111", "name": "Alpha", "aliases": [], "executables": [{"name": "alpha.exe", "os": "win32"}]},
    ]).encode("utf-8")
    RAW_V2 = json.dumps([
        {"id": "111111111", "name": "Alpha", "aliases": [], "executables": [{"name": "alpha.exe", "os": "win32"}]},
        {"id": "222222222", "name": "Beta", "aliases": ["B"], "executables": [{"name": "beta.exe", "os": "win32"}]},
    ]).encode("utf-8")

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.cache = self.root / "gamelist-cache.json"

    def tearDown(self):
        self.tmp.cleanup()

    def test_fresh_cache_zero_network_calls(self):
        self.cache.write_bytes(self.RAW_V1)
        os.utime(self.cache, (1000.0, 1000.0))
        core._write_parsed(core.parsed_cache_path(self.cache), self.cache.stat(), core.parse_games(json.loads(self.RAW_V1)))
        core._write_meta(core.meta_cache_path(self.cache), etag='"v1"', last_modified="Mon, 01 Jan 2026 00:00:00 GMT", fetched_at=1000.0)

        calls = []

        def fake_urlopen(req, timeout=None):
            calls.append((req, timeout))
            raise AssertionError("network must not be called for fresh cache")

        games, src = core.load_game_list(self.cache, urlopen=fake_urlopen, now=lambda: 1000.0 + 3600.0)
        self.assertEqual(src, "cache")
        self.assertEqual([g["name"] for g in games], ["Alpha"])
        self.assertEqual(calls, [])

    def test_stale_cache_304_keeps_cache_and_refreshes_timestamp(self):
        self.cache.write_bytes(self.RAW_V1)
        os.utime(self.cache, (1000.0, 1000.0))
        core._write_parsed(core.parsed_cache_path(self.cache), self.cache.stat(), core.parse_games(json.loads(self.RAW_V1)))
        core._write_meta(core.meta_cache_path(self.cache), etag='"v1"', last_modified="Mon, 01 Jan 2026 00:00:00 GMT", fetched_at=1000.0)

        seen_headers = []
        t_now = 1000.0 + 25 * 3600

        def fake_urlopen(req, timeout=None):
            seen_headers.append(dict(req.header_items()))
            raise urllib.error.HTTPError(req.full_url, 304, "Not Modified", {"ETag": '"v1"'}, io.BytesIO(b""))

        games, src = core.load_game_list(self.cache, urlopen=fake_urlopen, now=lambda: t_now)
        self.assertEqual(src, "not_modified")
        self.assertEqual([g["name"] for g in games], ["Alpha"])
        self.assertEqual(seen_headers[0].get("If-none-match"), '"v1"')
        self.assertEqual(seen_headers[0].get("If-modified-since"), "Mon, 01 Jan 2026 00:00:00 GMT")
        self.assertEqual(seen_headers[0].get("Accept-encoding"), "gzip")

        meta = json.loads(core.meta_cache_path(self.cache).read_bytes())
        self.assertEqual(meta["fetched_at"], t_now)
        self.assertEqual(self.cache.read_bytes(), self.RAW_V1)

        # Now fresh again -> zero network calls
        def fail_urlopen(req, timeout=None):
            raise AssertionError("should be fresh after 304 timestamp refresh")

        games2, src2 = core.load_game_list(self.cache, urlopen=fail_urlopen, now=lambda: t_now + 60.0)
        self.assertEqual(src2, "cache")
        self.assertEqual([g["name"] for g in games2], ["Alpha"])

    def test_200_updates_raw_and_parsed_caches_atomically_with_gzip(self):
        self.cache.write_bytes(self.RAW_V1)
        os.utime(self.cache, (1000.0, 1000.0))
        core._write_parsed(core.parsed_cache_path(self.cache), self.cache.stat(), core.parse_games(json.loads(self.RAW_V1)))
        core._write_meta(core.meta_cache_path(self.cache), etag='"v1"', last_modified=None, fetched_at=1000.0)

        gz_v2 = gzip.compress(self.RAW_V2)
        t_now = 1000.0 + 30 * 3600

        def fake_urlopen(req, timeout=None):
            return FakeResponse(gz_v2, status=200, headers={"Content-Encoding": "gzip", "ETag": '"v2"', "Last-Modified": "Tue, 02 Jan 2026 00:00:00 GMT"})

        games, src = core.load_game_list(self.cache, urlopen=fake_urlopen, now=lambda: t_now)
        self.assertEqual(src, "discord")
        self.assertEqual([g["name"] for g in games], ["Alpha", "Beta"])
        self.assertEqual(self.cache.read_bytes(), self.RAW_V2)

        parsed_obj = json.loads(core.parsed_cache_path(self.cache).read_bytes())
        self.assertEqual([g["name"] for g in parsed_obj["games"]], ["Alpha", "Beta"])
        self.assertEqual(parsed_obj["raw_size"], len(self.RAW_V2))

        meta = json.loads(core.meta_cache_path(self.cache).read_bytes())
        self.assertEqual(meta["etag"], '"v2"')
        self.assertEqual(meta["fetched_at"], t_now)

        # No leftover .tmp files
        self.assertEqual(list(self.root.glob("*.tmp")), [])

        # Subsequent load uses updated parsed cache with zero network calls
        games2, src2 = core.load_game_list(
            self.cache,
            urlopen=lambda *a, **kw: (_ for _ in ()).throw(AssertionError("unexpected network call")),
            now=lambda: t_now + 10.0,
        )
        self.assertEqual(src2, "cache")
        self.assertEqual([g["name"] for g in games2], ["Alpha", "Beta"])

    def test_network_failure_with_and_without_cache(self):
        def failing_urlopen(req, timeout=None):
            raise urllib.error.URLError("connection refused")

        # Without cache -> clear RuntimeError
        with self.assertRaises(RuntimeError) as ctx:
            core.load_game_list(self.cache, urlopen=failing_urlopen)
        self.assertIn("Could not download the game list", str(ctx.exception))
        self.assertIn(self.cache.name, str(ctx.exception))

        # With stale cache -> falls back to cache
        self.cache.write_bytes(self.RAW_V1)
        os.utime(self.cache, (1000.0, 1000.0))
        games, src = core.load_game_list(self.cache, urlopen=failing_urlopen, now=lambda: 1000.0 + 48 * 3600)
        self.assertEqual(src, "cache")
        self.assertEqual([g["name"] for g in games], ["Alpha"])

    def test_corrupt_cache_falls_back_to_fresh_download(self):
        self.cache.write_bytes(b"{corrupt json!!!")
        core.parsed_cache_path(self.cache).write_bytes(b"not json")
        core._write_meta(core.meta_cache_path(self.cache), etag='"bad"', last_modified="old", fetched_at=999999.0)

        seen_headers = []

        def fake_urlopen(req, timeout=None):
            seen_headers.append(dict(req.header_items()))
            return FakeResponse(self.RAW_V2, status=200, headers={"ETag": '"v2"'})

        games, src = core.load_game_list(self.cache, urlopen=fake_urlopen, now=lambda: 1000000.0)
        self.assertEqual(src, "discord")
        self.assertEqual([g["name"] for g in games], ["Alpha", "Beta"])
        # Must NOT send conditional headers when cache was corrupt
        self.assertNotIn("If-none-match", seen_headers[0])
        self.assertNotIn("If-modified-since", seen_headers[0])
        self.assertEqual(self.cache.read_bytes(), self.RAW_V2)

    def test_includes_games_without_win32_exes_and_upgrades_v1_parsed_cache(self):
        raw = json.dumps([
            {"id": "111111111", "name": "HasExe", "aliases": [], "executables": [{"name": "a.exe", "os": "win32"}]},
            {"id": "1499976477939077171", "name": "Assassin's Creed Black Flag Resynced", "aliases": [], "executables": []},
            {"id": "222222222", "name": "UnsafeExe", "aliases": [], "executables": [{"name": "../evil.exe", "os": "win32"}]},
        ]).encode("utf-8")
        self.cache.write_bytes(raw)
        os.utime(self.cache, (1000.0, 1000.0))
        st = self.cache.stat()
        # Simulate stale v1 parsed cache missing exe-less games
        core.parsed_cache_path(self.cache).write_bytes(json.dumps({
            "v": 1,
            "raw_size": st.st_size,
            "raw_mtime_ns": st.st_mtime_ns,
            "games": [{"id": "111111111", "name": "HasExe", "aliases": [], "exes": [{"name": "a.exe", "is_launcher": False}]}],
        }).encode("utf-8"))
        core._write_meta(core.meta_cache_path(self.cache), etag='"v1"', last_modified=None, fetched_at=1000.0)

        games, src = core.load_game_list(
            self.cache,
            urlopen=lambda *a, **kw: (_ for _ in ()).throw(AssertionError("unexpected network call")),
            now=lambda: 1100.0,
        )
        self.assertEqual(src, "cache")
        found = core.find_by_id(games, "1499976477939077171")
        self.assertIsNotNone(found)
        self.assertEqual(found["exes"], [])
        unsafe = core.find_by_id(games, "222222222")
        self.assertIsNotNone(unsafe)
        self.assertEqual(unsafe["exes"], [])

        # Upgraded parsed cache should now have version 2
        upgraded = json.loads(core.parsed_cache_path(self.cache).read_bytes())
        self.assertEqual(upgraded["v"], core.PARSED_CACHE_VERSION)
        self.assertEqual(len(upgraded["games"]), 3)


class DefaultExeAndRPCTests(unittest.TestCase):
    def test_default_exe_name_safe(self):
        for name in ["Assassin's Creed Black Flag Resynced", "CON", "aux", "???", ""]:
            exe = core.default_exe_name(name)
            segs = core.split_exe_name(exe)
            self.assertEqual(len(segs), 1)
            self.assertTrue(segs[0].endswith(".exe"))

    def test_discord_rpc_handshake_and_activity(self):
        sent = []

        def frame(op, obj):
            data = json.dumps(obj).encode("utf-8")
            return struct.pack("<II", op, len(data)) + data

        replies = io.BytesIO(
            frame(0, {"evt": "READY"}) + frame(1, {"cmd": "SET_ACTIVITY", "evt": None})
        )

        class FakePipe:
            def __init__(self):
                self.closed = False
            def write(self, data):
                sent.append(data)
            def flush(self):
                pass
            def read(self, n):
                return replies.read(n)
            def close(self):
                self.closed = True

        pipe = FakePipe()
        rpc = core.DiscordRPC(pipe_opener=lambda p: pipe)
        rpc.start("1499976477939077171", "Assassin's Creed Black Flag Resynced")
        self.assertTrue(rpc.active)
        self.assertEqual(len(sent), 2)

        op0, len0 = struct.unpack("<II", sent[0][:8])
        self.assertEqual(op0, 0)
        self.assertEqual(json.loads(sent[0][8:8 + len0])["client_id"], "1499976477939077171")

        op1, len1 = struct.unpack("<II", sent[1][:8])
        self.assertEqual(op1, 1)
        self.assertEqual(json.loads(sent[1][8:8 + len1])["cmd"], "SET_ACTIVITY")

        self.assertTrue(rpc.stop())
        self.assertTrue(pipe.closed)
        self.assertFalse(rpc.active)


if __name__ == "__main__":
    unittest.main()
