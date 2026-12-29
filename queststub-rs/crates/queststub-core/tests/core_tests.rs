use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::write::GzEncoder;
use flate2::Compression;
use queststub_core::rpc::{DiscordRpc, PipeConnector, PipeStream};
use queststub_core::runner::{ProcessHandle, ProcessSpawner, Runner};
use queststub_core::{
    check_access, default_exe_name, device_id_hash, evaluate_banlist,
    evaluate_update_requirement, fetch_game_icon, find_by_id, load_game_list, load_settings,
    meta_cache_path, parse_games, parse_iso8601_utc, parse_sha256_manifest, parsed_cache_path,
    probe_discord_user, save_settings, search, sha256_hex, split_exe_name, stub_target,
    watch_access_status, watch_access_step, AppSettings, HttpRequest, HttpResponse, HttpTransport,
    LoadSource, StubError, UpdatePolicy, UpdateState,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn split_exe_name_ok_and_rejected() {
    assert_eq!(split_exe_name("overwatch.exe").unwrap(), vec!["overwatch.exe"]);
    assert_eq!(split_exe_name("win64/gmod.exe").unwrap(), vec!["win64", "gmod.exe"]);
    assert_eq!(split_exe_name(">hl2.exe").unwrap(), vec!["hl2.exe"]);
    assert_eq!(split_exe_name("a\\b\\c.EXE").unwrap(), vec!["a", "b", "c.EXE"]);

    for bad in [
        "../evil.exe",
        "a/../../evil.exe",
        "C:/x.exe",
        "con.exe",
        "NUL.exe",
        "a/aux/b.exe",
        "tool.dll",
        "",
        "   ",
        "x?.exe",
        "q\".exe",
        "dir./a.exe",
        "dir /a.exe",
    ] {
        assert!(split_exe_name(bad).is_err(), "expected error for {bad:?}");
    }
    let long = format!("{}.exe", "x".repeat(150));
    assert!(split_exe_name(&long).is_err());
}

#[test]
fn stub_target_inside_games_dir() {
    let tmp = TempDir::new("qs_target");
    let t = stub_target(tmp.path(), "356875221078245376", "win64/gmod.exe").unwrap();
    assert!(t.starts_with(tmp.path().join("356875221078245376")));

    for bad in ["../x", "12", "abc", &"1".repeat(40), ""] {
        assert!(stub_target(tmp.path(), bad, "a.exe").is_err());
    }
}

#[test]
fn parse_and_search_games() {
    let raw = br#"[
        {"id": "111111111", "name": "Beta", "aliases": ["Bee"], "executables": [
            {"name": "beta.exe", "os": "win32", "is_launcher": false},
            {"name": "beta", "os": "linux"}
        ]},
        {"id": "222222222", "name": "alpha", "executables": [{"name": "../x.exe", "os": "win32"}]},
        {"id": "333333333", "name": "Gamma", "executables": [{"name": "g.exe", "os": "win32", "is_launcher": true}]},
        {"id": "333333333", "name": "dup", "executables": [{"name": "d.exe", "os": "win32"}]},
        {"id": "1499976477939077171", "name": "Assassin's Creed Black Flag Resynced", "executables": []},
        {"id": "bad", "name": "x", "executables": [{"name": "x.exe", "os": "win32"}]}
    ]"#;

    let win_only = parse_games(raw, false).unwrap();
    assert_eq!(
        win_only.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        vec!["Beta", "Gamma"]
    );

    let all = parse_games(raw, true).unwrap();
    assert_eq!(all.len(), 4);
    assert!(find_by_id(&all, "1499976477939077171").is_some());
    assert_eq!(search(&all, "bee", 50)[0].name, "Beta");
    assert_eq!(search(&all, "3333", 50)[0].id, "333333333");
}

struct MockTransport {
    calls: Cell<usize>,
    last_req: std::cell::RefCell<Option<HttpRequest>>,
    handler: Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, StubError>>,
}

impl HttpTransport for MockTransport {
    fn get(&self, req: &HttpRequest) -> Result<HttpResponse, StubError> {
        self.calls.set(self.calls.get() + 1);
        *self.last_req.borrow_mut() = Some(req.clone());
        (self.handler)(req)
    }
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[test]
fn cache_fresh_304_gzip200_error_and_corrupt() {
    let tmp = TempDir::new("qs_cache");
    let cache = tmp.path().join("gamelist-cache.json");
    let v1 = br#"[{"id":"111111111","name":"Alpha","aliases":[],"executables":[{"name":"a.exe","os":"win32"}]}]"#;
    let v2 = br#"[{"id":"111111111","name":"Alpha","aliases":[],"executables":[{"name":"a.exe","os":"win32"}]},{"id":"1499976477939077171","name":"AC","aliases":[],"executables":[]}]"#;

    // 1. Download 200 gzipped when no cache exists
    let v2_gz = gzip_bytes(v2);
    let t1 = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(move |_| {
            Ok(HttpResponse {
                status: 200,
                body: v2_gz.clone(),
                content_encoding: Some("gzip".into()),
                etag: Some("\"etag2\"".into()),
                last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT".into()),
            })
        }),
    };
    let t_now = queststub_core::gamelist::now_unix_secs();
    let (games, src) = load_game_list(&cache, "https://discord.com/api/applications/detectable", false, &t1, t_now).unwrap();
    assert_eq!(src, LoadSource::Discord);
    assert_eq!(games.len(), 2);
    assert!(parsed_cache_path(&cache).is_file());
    assert!(meta_cache_path(&cache).is_file());

    // 2. Fresh cache -> zero network calls
    let t_fail = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|_| panic!("network must not be called for fresh cache")),
    };
    let (games_fresh, src_fresh) = load_game_list(&cache, "https://discord.com/api/applications/detectable", false, &t_fail, t_now + 3600.0).unwrap();
    assert_eq!(src_fresh, LoadSource::Cache);
    assert_eq!(games_fresh.len(), 2);
    assert_eq!(t_fail.calls.get(), 0);

    // 3. Stale cache -> conditional request -> 304 refreshes timestamp
    let t_304 = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|_| {
            Ok(HttpResponse {
                status: 304,
                body: Vec::new(),
                content_encoding: None,
                etag: Some("\"etag2\"".into()),
                last_modified: None,
            })
        }),
    };
    let t_stale = t_now + 25.0 * 3600.0;
    let (games_304, src_304) = load_game_list(&cache, "https://discord.com/api/applications/detectable", false, &t_304, t_stale).unwrap();
    assert_eq!(src_304, LoadSource::NotModified);
    assert_eq!(games_304.len(), 2);
    let sent = t_304.last_req.borrow().clone().unwrap();
    assert_eq!(sent.if_none_match.as_deref(), Some("\"etag2\""));
    assert_eq!(sent.if_modified_since.as_deref(), Some("Mon, 01 Jan 2026 00:00:00 GMT"));

    // Subsequent call after 304 is fresh again -> 0 network calls
    let (_, src_after_304) = load_game_list(&cache, "https://discord.com/api/applications/detectable", false, &t_fail, t_stale + 60.0).unwrap();
    assert_eq!(src_after_304, LoadSource::Cache);

    // 4. Network failure with stale cache -> returns cache; without cache -> clear error
    let t_err = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|_| Err(StubError::new("connection refused"))),
    };
    let (games_fb, src_fb) = load_game_list(&cache, "https://discord.com/api/applications/detectable", true, &t_err, t_stale).unwrap();
    assert_eq!(src_fb, LoadSource::Cache);
    assert_eq!(games_fb.len(), 2);

    let missing_cache = tmp.path().join("missing.json");
    let err = load_game_list(&missing_cache, "https://discord.com/api/applications/detectable", false, &t_err, t_stale).unwrap_err();
    assert!(err.to_string().contains("Could not download the game list"));

    // 5. Corrupt cache -> fresh unconditional download
    fs::write(&cache, b"{corrupt").unwrap();
    fs::write(parsed_cache_path(&cache), b"bad").unwrap();
    let t_v1 = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(move |_| {
            Ok(HttpResponse {
                status: 200,
                body: v1.to_vec(),
                content_encoding: None,
                etag: Some("\"etag1\"".into()),
                last_modified: None,
            })
        }),
    };
    let (games_rec, src_rec) = load_game_list(&cache, "https://discord.com/api/applications/detectable", false, &t_v1, t_stale).unwrap();
    assert_eq!(src_rec, LoadSource::Discord);
    assert_eq!(games_rec.len(), 1);
    let sent_corrupt = t_v1.last_req.borrow().clone().unwrap();
    assert!(sent_corrupt.if_none_match.is_none());
}

struct FakeProc {
    pid: u32,
    alive: Arc<Mutex<bool>>,
}

impl ProcessHandle for FakeProc {
    fn id(&self) -> u32 {
        self.pid
    }
    fn try_wait(&mut self) -> Result<Option<i32>, StubError> {
        Ok(if *self.alive.lock().unwrap() { None } else { Some(0) })
    }
    fn kill(&mut self) -> Result<(), StubError> {
        *self.alive.lock().unwrap() = false;
        Ok(())
    }
}

struct FakeSpawner {
    next_pid: Cell<u32>,
    procs: Arc<Mutex<Vec<Arc<Mutex<bool>>>>>,
}

impl ProcessSpawner for FakeSpawner {
    fn spawn(&self, _exe: &Path, _title: &str, _cwd: &Path) -> Result<Box<dyn ProcessHandle>, StubError> {
        let pid = self.next_pid.get();
        self.next_pid.set(pid + 1);
        let alive = Arc::new(Mutex::new(true));
        self.procs.lock().unwrap().push(alive.clone());
        Ok(Box::new(FakeProc { pid, alive }))
    }
}

#[test]
fn runner_start_stop_reap_cleanup() {
    let tmp = TempDir::new("qs_runner");
    let stub = tmp.path().join("stub.exe");
    fs::write(&stub, b"MZ-fake-stub").unwrap();
    let procs = Arc::new(Mutex::new(Vec::new()));
    let spawner = Box::new(FakeSpawner {
        next_pid: Cell::new(100),
        procs: procs.clone(),
    });
    let games_dir = tmp.path().join("games");
    let mut r = Runner::new(&games_dir, &stub, None, spawner);

    let s = r.start("356875221078245376", "Some Game", "win64/some.exe").unwrap();
    assert_eq!(fs::read(&s.target).unwrap(), b"MZ-fake-stub");

    assert!(r.start("356875221078245376", "Some Game", "win64/SOME.EXE").is_err());

    r.start("111111111", "Other", "other.exe").unwrap();
    fs::create_dir_all(games_dir.join("notes")).unwrap();
    *procs.lock().unwrap()[0].lock().unwrap() = false;
    assert_eq!(r.reap().len(), 1);

    let (removed, errors) = r.cleanup();
    assert_eq!(removed, vec!["356875221078245376"]);
    assert!(errors.is_empty());
    assert!(games_dir.join("notes").is_dir());
    assert!(games_dir.join("111111111").is_dir());

    assert_eq!(r.stop_all(), 1);
}

#[test]
fn default_exe_and_discord_rpc_test() {
    for name in ["Assassin's Creed Black Flag Resynced", "CON", "aux", "???", ""] {
        let exe = default_exe_name(name);
        assert!(split_exe_name(&exe).is_ok());
    }

    fn frame(op: u32, json: &str) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&op.to_le_bytes());
        v.extend_from_slice(&(json.len() as u32).to_le_bytes());
        v.extend_from_slice(json.as_bytes());
        v
    }

    struct FakePipe {
        reads: VecDeque<u8>,
        writes: Arc<Mutex<Vec<u8>>>,
    }
    impl Read for FakePipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.reads.len());
            for b in buf.iter_mut().take(n) {
                *b = self.reads.pop_front().unwrap();
            }
            Ok(n)
        }
    }
    impl Write for FakePipe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    struct FakeConn(Arc<Mutex<Vec<u8>>>);
    impl PipeConnector for FakeConn {
        fn open(&self, _path: &str) -> Result<Box<dyn PipeStream>, io::Error> {
            let mut reads = VecDeque::new();
            reads.extend(frame(0, r#"{"evt":"READY","data":{"user":{"id":"9876543210","username":"yasiru_dev","global_name":"Yasiru"}}}"#));
            reads.extend(frame(1, r#"{"cmd":"SET_ACTIVITY"}"#));
            Ok(Box::new(FakePipe {
                reads,
                writes: self.0.clone(),
            }))
        }
    }

    let writes = Arc::new(Mutex::new(Vec::new()));
    let mut rpc = DiscordRpc::new(Box::new(FakeConn(writes.clone())));
    rpc.start("1499976477939077171", "Assassin's Creed Black Flag Resynced").unwrap();
    assert!(rpc.active());
    let u = rpc.user.as_ref().expect("Discord user should be extracted from READY");
    assert_eq!(u.id, "9876543210");
    assert_eq!(u.username, "yasiru_dev");
    assert_eq!(u.global_name, "Yasiru");
    assert!(!writes.lock().unwrap().is_empty());
    assert!(rpc.stop());
    assert!(!rpc.active());

    let probed = probe_discord_user("1499976477939077171", &FakeConn(writes)).unwrap();
    assert_eq!(probed.id, "9876543210");
    assert_eq!(probed.username, "yasiru_dev");
}

#[test]
fn icon_hash_parsed_and_cached() {
    let raw = br#"[{"id":"1499976477939077171","name":"AC","icon_hash":"8f711c72fd910d84cb0f00b0b503d3d0","executables":[]},{"id":"222222222","name":"BadHash","icon_hash":"../evil","executables":[]}]"#;
    let games = parse_games(raw, true).unwrap();
    assert_eq!(
        find_by_id(&games, "1499976477939077171").unwrap().icon_hash.as_deref(),
        Some("8f711c72fd910d84cb0f00b0b503d3d0")
    );
    assert_eq!(find_by_id(&games, "222222222").unwrap().icon_hash, None);

    let tmp = TempDir::new("qs_icon");
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload".to_vec();
    let expected = png_bytes.clone();
    let t = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(move |_| {
            Ok(HttpResponse {
                status: 200,
                body: png_bytes.clone(),
                content_encoding: None,
                etag: None,
                last_modified: None,
            })
        }),
    };
    let got = fetch_game_icon(tmp.path(), "1499976477939077171", "8f711c72fd910d84cb0f00b0b503d3d0", &t).unwrap();
    assert_eq!(got, expected);
    assert_eq!(t.calls.get(), 1);

    // Second fetch hits local disk cache without network call
    let got2 = fetch_game_icon(tmp.path(), "1499976477939077171", "8f711c72fd910d84cb0f00b0b503d3d0", &t).unwrap();
    assert_eq!(got2, expected);
    assert_eq!(t.calls.get(), 1);

    // Traversal hash rejected
    assert!(fetch_game_icon(tmp.path(), "1499976477939077171", "../bad", &t).is_err());
}

#[test]
fn sha256_and_manifest_parsing() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );

    let txt = "\
# Release checksums
ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  QuestStub.exe
E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855 *dist/stub.exe
badhash QuestStub.exe
";
    let parsed = parse_sha256_manifest(txt);
    assert_eq!(
        parsed,
        vec![
            (
                "QuestStub.exe".to_string(),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string()
            ),
            (
                "stub.exe".to_string(),
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string()
            ),
        ]
    );
}

#[test]
fn banlist_fail_closed_and_matching() {
    let dev = device_id_hash();
    assert_eq!(dev.len(), 64);

    // Allowed
    let ok_json = br#"{"kill_switch":false,"min_version":"1.0.0","banned_ids":["0000"]}"#;
    assert!(evaluate_banlist(ok_json, &dev, "1.0.0").is_ok());

    // Banned string ID
    let banned_str = format!(r#"{{"banned_ids":["{}"]}}"#, dev.to_uppercase());
    assert!(evaluate_banlist(banned_str.as_bytes(), &dev, "1.0.0").is_err());

    // Banned detailed entry with custom reason
    let banned_det = format!(
        r#"{{"banned_ids":[{{"id":"{dev}","reason":"Abuse detected"}}]}}"#
    );
    let err = evaluate_banlist(banned_det.as_bytes(), &dev, "1.0.0").unwrap_err();
    assert_eq!(err.to_string(), "Abuse detected");

    // Kill switch
    let ks = br#"{"kill_switch":true,"message":"Maintenance"}"#;
    assert_eq!(
        evaluate_banlist(ks, &dev, "1.0.0").unwrap_err().to_string(),
        "Maintenance"
    );

    // Min version
    let mv = br#"{"min_version":"2.0.0"}"#;
    assert!(evaluate_banlist(mv, &dev, "1.0.0").is_err());

    // Network failure -> fail-closed
    let t_err = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|_| Err(StubError::new("offline"))),
    };
    assert!(check_access("https://example.com/banlist.json", &dev, "1.0.0", &t_err).is_err());

    // HTTP 404 -> fail-closed
    let t_404 = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|_| {
            Ok(HttpResponse {
                status: 404,
                body: Vec::new(),
                content_encoding: None,
                etag: None,
                last_modified: None,
            })
        }),
    };
    assert!(check_access("https://example.com/banlist.json", &dev, "1.0.0", &t_404).is_err());

    // Gzip-compressed response + /api/check query params
    let t_gz = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|req| {
            assert!(req.url.contains("device_id="));
            assert!(req.url.contains("version=1.0.0"));
            Ok(HttpResponse {
                status: 200,
                body: gzip_bytes(br#"{"kill_switch":false,"min_version":"1.0.0","banned_ids":[]}"#),
                content_encoding: Some("gzip".into()),
                etag: None,
                last_modified: None,
            })
        }),
    };
    assert!(check_access("https://example.com/api/check", &dev, "1.0.0", &t_gz).is_ok());

    // Live watch_access_step transitions from /api/check (None rev) -> /api/wait (Some rev) and catches ban
    let dev_clone = dev.clone();
    let t_watch = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(move |req| {
            if req.url.contains("/api/wait") {
                assert!(req.url.contains("rev=42"));
                let body = format!(r#"{{"rev":"43","banned_ids":[{{"id":"{dev_clone}","reason":"Banned live"}}]}}"#);
                Ok(HttpResponse {
                    status: 200,
                    body: body.into_bytes(),
                    content_encoding: None,
                    etag: None,
                    last_modified: None,
                })
            } else {
                assert!(req.url.contains("/api/check"));
                Ok(HttpResponse {
                    status: 200,
                    body: br#"{"rev":"42","banned_ids":[]}"#.to_vec(),
                    content_encoding: None,
                    etag: None,
                    last_modified: None,
                })
            }
        }),
    };
    let (rev1, r1) = watch_access_step("https://example.com/api/check", &dev, "1.0.0", None, &t_watch);
    assert!(r1.is_ok());
    assert_eq!(rev1.as_deref(), Some("42"));
    let (rev2, r2) = watch_access_step("https://example.com/api/check", &dev, "1.0.0", rev1.as_deref(), &t_watch);
    assert_eq!(rev2.as_deref(), Some("43"));
    assert_eq!(r2.unwrap_err().to_string(), "Banned live");

    // watch_access_status distinguishes server ban (is_banned=true) vs offline error (is_banned=false)
    let (_, ban_denial) = watch_access_status("https://example.com/api/check", &dev, "1.0.0", rev1.as_deref(), &t_watch);
    let bd = ban_denial.unwrap_err();
    assert!(bd.is_banned);
    assert!(!bd.is_transient);
    assert_eq!(bd.reason, "Banned live");

    let (_, net_denial) = watch_access_status("https://example.com/api/check", &dev, "1.0.0", None, &t_err);
    let nd = net_denial.unwrap_err();
    assert!(!nd.is_banned);
    assert!(nd.is_transient);

    // HTTP 500 -> transient=true, is_banned=false
    let t_500 = MockTransport {
        calls: Cell::new(0),
        last_req: Default::default(),
        handler: Box::new(|_| {
            Ok(HttpResponse {
                status: 500,
                body: Vec::new(),
                content_encoding: None,
                etag: None,
                last_modified: None,
            })
        }),
    };
    let (_, d500) = watch_access_status("https://example.com/api/check", &dev, "1.0.0", None, &t_500);
    let d500 = d500.unwrap_err();
    assert!(!d500.is_banned);
    assert!(d500.is_transient);
}

#[test]
fn runner_purge_on_ban_stops_and_deletes_games() {
    let tmp = TempDir::new("qs_purge");
    let stub = tmp.path().join("stub.exe");
    fs::write(&stub, b"MZ-fake-stub").unwrap();
    let games = tmp.path().join("games");
    let procs = Arc::new(Mutex::new(Vec::new()));
    let mut runner = Runner::new(
        &games,
        &stub,
        None,
        Box::new(FakeSpawner {
            next_pid: Cell::new(200),
            procs: procs.clone(),
        }),
    );

    runner.start("111111111", "Alpha", "a.exe").unwrap();
    runner.start("222222222", "Beta", "b.exe").unwrap();
    assert!(games.join("111111111").is_dir());
    assert!(games.join("222222222").is_dir());

    let (killed, removed, errors) = runner.purge_on_ban();
    assert!(errors.is_empty());
    assert_eq!(killed, 2);
    assert_eq!(removed.len(), 2);
    assert!(runner.running.is_empty());
    assert!(!games.join("111111111").exists());
    assert!(!games.join("222222222").exists());
    assert!(!*procs.lock().unwrap()[0].lock().unwrap());
    assert!(!*procs.lock().unwrap()[1].lock().unwrap());
}

#[test]
fn update_policy_settings_and_two_day_deadline() {
    let tmp = TempDir::new("qs_upd");
    let settings_path = tmp.path().join("settings.json");

    let mut settings = load_settings(&settings_path);
    assert!(settings.auto_update);
    settings.auto_update = false;
    save_settings(&settings_path, &settings).unwrap();
    let mut reloaded = load_settings(&settings_path);
    assert!(!reloaded.auto_update);

    let released_iso = "2026-12-28T00:00:00Z";
    let t0 = parse_iso8601_utc(released_iso).unwrap();
    assert_eq!(parse_iso8601_utc("2026-12-28 00:00:00"), Some(t0));

    let policy = UpdatePolicy {
        latest_version: "1.0.5".to_string(),
        latest_released_at: Some(released_iso.to_string()),
        force_after_days: 2.0,
        release_url: "https://example.com/releases".to_string(),
    };

    // Already on 1.0.5 -> UpToDate
    assert_eq!(
        evaluate_update_requirement("1.0.5", &policy, &mut reloaded, &settings_path, t0),
        UpdateState::UpToDate
    );

    // 1.0.4 with auto_update=false and < 2 days -> Available
    let st_day1 = evaluate_update_requirement("1.0.4", &policy, &mut reloaded, &settings_path, t0 + 86_400.0);
    match st_day1 {
        UpdateState::Available { remaining_secs, .. } => assert!((remaining_secs - 86_400.0).abs() < 1.0),
        other => panic!("expected Available, got {other:?}"),
    }

    // 1.0.4 with auto_update=false and >= 2 days -> MandatoryAuto { overdue: true }
    let st_day2 = evaluate_update_requirement("1.0.4", &policy, &mut reloaded, &settings_path, t0 + 172_805.0);
    match st_day2 {
        UpdateState::MandatoryAuto { overdue, .. } => assert!(overdue),
        other => panic!("expected MandatoryAuto overdue, got {other:?}"),
    }

    // 1.0.4 with auto_update=true immediately -> MandatoryAuto { overdue: false }
    reloaded.auto_update = true;
    let st_auto = evaluate_update_requirement("1.0.4", &policy, &mut reloaded, &settings_path, t0 + 60.0);
    match st_auto {
        UpdateState::MandatoryAuto { overdue, .. } => assert!(!overdue),
        other => panic!("expected MandatoryAuto immediate, got {other:?}"),
    }
    let _ = AppSettings::default();
}

#[test]
#[ignore]
fn live_winhttp_smoke() {
    use queststub_core::gamelist::{now_unix_secs, WinHttpTransport};
    use queststub_core::DETECTABLE_URL;
    let tmp = TempDir::new("qs_live");
    let cache = tmp.path().join("gamelist-cache.json");
    let t0 = std::time::Instant::now();
    let res = load_game_list(&cache, DETECTABLE_URL, true, &WinHttpTransport, now_unix_secs());
    match res {
        Ok((games, src)) => {
            println!("OK src={:?} games={} elapsed={:.1}s", src, games.len(), t0.elapsed().as_secs_f64());
        }
        Err(e) => {
            panic!("load_game_list failed after {:.1}s: {}", t0.elapsed().as_secs_f64(), e);
        }
    }
}
