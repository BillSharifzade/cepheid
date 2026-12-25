//! Drives the real server and the real binary.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cepheid::api::App;
use cepheid::db::{Db, Options};
use cepheid::http::{self, ServerConfig, ServerHandle};
use cepheid::music::{synth, wav};
use cepheid::scrape;
use common::*;

fn start(db: Db, now: i64) -> (ServerHandle, u16) {
    let mut app = App::new(
        Arc::new(db),
        Default::default(),
        scrape::initial_status(&[]),
    );
    app.clock = Arc::new(move || now);
    let l = http::bind_in_range("127.0.0.1", 41702..=41719).unwrap();
    let cfg = ServerConfig {
        max_body: 4096,
        ..ServerConfig::default()
    };
    let srv = http::serve(l, Arc::new(app), cfg).unwrap();
    let port = srv.addr().port();
    (srv, port)
}

fn get(port: u16, path: &str) -> http::ClientResponse {
    http::get(
        &format!("http://127.0.0.1:{port}{path}"),
        Duration::from_secs(60),
        64 << 20,
    )
    .unwrap()
}

fn json(port: u16, path: &str) -> (u16, serde_json::Value) {
    let r = get(port, path);
    (r.status, serde_json::from_slice(&r.body).unwrap())
}

fn post(port: u16, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out.split(' ').nth(1).unwrap().parse().unwrap();
    (
        status,
        out.split("\r\n\r\n").nth(1).unwrap_or("").to_owned(),
    )
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[test]
fn queries_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = simulated_db(dir.path(), 120, 1);
    let now = START + 120_000;
    let (srv, port) = start(db, now);

    let q = enc("sum(http_requests_total)");
    let (st, v) = json(port, &format!("/api/query?query={q}"));
    assert_eq!(st, 200);
    assert_eq!(v["data"]["resultType"], "vector");
    let total: f64 = v["data"]["result"][0]["value"][1]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(total > 5_000.0, "{total}");

    let q = enc("sum by (route) (rate(http_requests_total[30s]))");
    let (st, v) = json(
        port,
        &format!("/api/query?query={q}&start=now-60s&end=now&step=10s"),
    );
    assert_eq!(st, 200);
    assert_eq!(v["data"]["result"].as_array().unwrap().len(), 3);
    assert_eq!(
        v["data"]["result"][0]["values"].as_array().unwrap().len(),
        7
    );

    for bad in [
        "/api/query",
        "/api/query?query=sum(",
        "/api/query?query=up&time=banana",
        "/api/query?query=x&start=now&end=now-1h",
    ] {
        let (st, v) = json(port, bad);
        assert_eq!(st, 400, "{bad}");
        assert_eq!(v["status"], "error");
    }
    let (st, _) = json(
        port,
        &format!(
            "/api/query?query={}&start=0&end=9999999999999&step=1",
            enc("up")
        ),
    );
    assert_eq!(st, 422, "too many steps is refused");
    assert_eq!(get(port, "/nope").status, 404);
    assert_eq!(post(port, "/api/query", "").0, 405);
    srv.shutdown();
}

#[test]
fn the_page_the_score_and_the_wav_agree_with_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let db = simulated_db(dir.path(), 240, 1);
    let now = START + 240_000;
    let expected = compose(&db, 20_000, 230_000, 12, 4.0);
    let (srv, port) = start(db, now);

    // The page carries a fresh nonce that matches its Content-Security-Policy.
    let one = get(port, "/");
    let two = get(port, "/");
    assert_eq!(one.status, 200);
    let html = String::from_utf8(one.body).unwrap();
    assert!(html.contains("<canvas") && !html.contains("__NONCE__"));
    // The policy has no 'unsafe-inline', so inline style attributes and event handlers would be
    // blocked by the browser. The page must not contain any.
    assert!(
        !html.contains(" style=\""),
        "the page has a style attribute"
    );
    assert!(
        !html.contains(" onclick=") && !html.contains(" onload=") && !html.contains(" oninput=")
    );
    assert_ne!(html, String::from_utf8(two.body).unwrap());

    // The score the page plays is the score the library composes.
    let url = format!(
        "/api/score?from={}&to={}&duration=48&bar=4",
        START + 20_000,
        START + 230_000
    );
    let (st, v) = json(port, &url);
    assert_eq!(st, 200);
    let events = v["events"].as_array().unwrap();
    assert_eq!(events.len(), expected.events.len());
    for (j, e) in events.iter().zip(&expected.events) {
        assert_eq!(j["t"].as_f64().unwrap(), e.t);
        assert_eq!(j["midi"].as_f64().unwrap(), e.midi);
        assert_eq!(
            j["inst"].as_str().unwrap(),
            serde_json::to_value(e.inst).unwrap().as_str().unwrap()
        );
    }
    assert_eq!(v["bars"].as_array().unwrap().len(), 12);
    assert!(
        v["instruments"]["bell"]["partials"]
            .as_array()
            .unwrap()
            .len()
            > 2
    );
    assert_eq!(
        v["bars"][10]["text"]
            .as_str()
            .unwrap()
            .contains("badly out of tune"),
        expected.bars[10].sour >= 0.7
    );

    // The WAV the server renders is the WAV the library renders.
    let r = get(
        port,
        &format!(
            "/api/render.wav?from={}&to={}&duration=48&rate=12000&mono=1",
            START + 20_000,
            START + 230_000
        ),
    );
    assert_eq!(r.status, 200);
    let got = wav::read(&r.body).unwrap();
    let want = synth::render(
        &expected.events,
        &synth::RenderOpts {
            rate: 12_000,
            length: Some(expected.length() + 4.0),
            reverb: true,
        },
    )
    .unwrap();
    assert_eq!((got.rate, got.channels), (12_000, 1));
    assert_eq!(got.samples, want.to_pcm16(true));

    for bad in [
        "/api/score?bar=0",
        "/api/score?bars=0",
        "/api/score?bars=9999",
        "/api/render.wav?rate=5",
        "/api/score?from=100&to=50",
    ] {
        assert_eq!(get(port, bad).status, 400, "{bad}");
    }
    // Live mode: aligned bars, and asking again gives the same music.
    let (_, a) = json(port, "/api/score?bars=6");
    let (_, b) = json(port, "/api/score?bars=6");
    assert_eq!(a["events"], b["events"]);
    srv.shutdown();
}

#[test]
fn head_is_answered_like_get_without_a_body() {
    let dir = tempfile::tempdir().unwrap();
    let db = simulated_db(dir.path(), 30, 1);
    let (srv, port) = start(db, START + 30_000);
    let raw = |method: &str, path: &str| {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        )
        .unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&out[..at]).into_owned(),
            out.len() - at - 4,
        )
    };
    let (head, body) = raw("HEAD", "/api/status");
    let (get_head, get_body) = raw("GET", "/api/status");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, 0);
    assert!(get_body > 0);
    let len = |h: &str| {
        h.lines()
            .find(|l| l.starts_with("Content-Length"))
            .map(str::to_owned)
    };
    assert!(len(&head).is_some());
    assert_eq!(len(&head).is_some(), len(&get_head).is_some());
    assert!(raw("HEAD", "/nope").0.starts_with("HTTP/1.1 404"));
    assert!(
        raw("HEAD", "/api/v1/push").0.starts_with("HTTP/1.1 405"),
        "push is POST only"
    );
    assert!(raw("DELETE", "/").0.starts_with("HTTP/1.1 405"));
    srv.shutdown();
}

#[test]
fn push_accepts_text_and_refuses_bad_or_oversized_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path(), Options::default()).unwrap();
    let (srv, port) = start(db, START);
    let (st, body) = post(
        port,
        "/api/v1/push?job=batch&instance=nightly",
        "jobs_done 12\njobs_failed{reason=\"disk\"} 1 1700000000000\n",
    );
    assert_eq!(st, 200, "{body}");
    assert!(body.contains("\"accepted\":2"));
    let (_, v) = json(
        port,
        &format!(
            "/api/query?query={}&time=1700000000000",
            enc("jobs_failed{job=\"batch\"}")
        ),
    );
    assert_eq!(v["data"]["result"][0]["metric"]["reason"], "disk");
    assert_eq!(
        post(port, "/api/v1/push", "x 1\n").0,
        400,
        "job is required"
    );
    assert_eq!(
        post(port, "/api/v1/push?job=a", "not a metric line\n").0,
        400
    );
    assert_eq!(
        post(port, "/api/v1/push?job=a", &"x 1\n".repeat(2000)).0,
        413
    );
    // Duplicates are counted, not stored twice.
    let (_, body) = post(
        port,
        "/api/v1/push?job=batch&instance=nightly",
        "jobs_done 12\n",
    );
    assert!(body.contains("\"duplicate\":1"), "{body}");
    srv.shutdown();
}

// ---- the real binary ----

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cepheid"))
}

fn run(args: &[&str]) -> String {
    let out = bin().args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn reap(mut c: Child) {
    let _ = c.kill();
    let _ = c.wait();
}

#[test]
fn the_cli_simulates_queries_and_renders_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("db");
    let d = d.to_str().unwrap();
    let out = run(&[
        "simulate",
        "--dir",
        d,
        "--start",
        "1700000000000",
        "--duration",
        "4m",
        "--interval",
        "2s",
    ]);
    assert!(out.contains("wrote"), "{out}");
    let q = run(&[
        "query",
        "--dir",
        d,
        "sum(http_requests_total)",
        "--time",
        "1700000200000",
    ]);
    assert!(q.contains("=>"), "{q}");

    let render = |name: &str| -> Vec<u8> {
        let wav = dir.path().join(name);
        let svg = dir.path().join(format!("{name}.svg"));
        run(&[
            "render",
            "--dir",
            d,
            "--from",
            "1700000020000",
            "--to",
            "1700000230000",
            "--duration",
            "24",
            "--rate",
            "12000",
            "--mono",
            "--tail",
            "2",
            "--out",
            wav.to_str().unwrap(),
            "--svg",
            svg.to_str().unwrap(),
        ]);
        let svg = std::fs::read_to_string(svg).unwrap();
        assert!(svg.starts_with("<svg") && svg.contains("badly out of tune"));
        std::fs::read(wav).unwrap()
    };
    let (a, b) = (render("a.wav"), render("b.wav"));
    assert_eq!(a, b, "two renders of the same period differ");
    let w = wav::read(&a).unwrap();
    assert_eq!((w.rate, w.channels), (12_000, 1));
    assert_eq!(w.samples.len(), 26 * 12_000);
    assert!(w.samples.iter().any(|s| s.abs() > 1000));

    let bad = bin()
        .args([
            "render",
            "--dir",
            d,
            "--from",
            "yesterday",
            "--to",
            "now",
            "--out",
            "x.wav",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("bad time"));
    let bad = bin().args(["query", "--dir", d, "sum("]).output().unwrap();
    assert!(!bad.status.success());
}

fn wait_for(port: u16, path: &str, ok: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let fetched = http::get(
            &format!("http://127.0.0.1:{port}{path}"),
            Duration::from_secs(2),
            1 << 20,
        );
        if let Ok(r) = fetched
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body)
            && ok(&v)
        {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {path}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn serve_scrapes_the_demo_target_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cepheid.toml");
    std::fs::write(
        &cfg,
        format!(
            "[server]\nlisten = \"127.0.0.1:41712\"\n[storage]\ndir = {:?}\n[[scrape]]\njob = \"demo\"\nurl = \"http://127.0.0.1:41713/metrics\"\ninterval = \"500ms\"\n",
            dir.path().join("data")
        ),
    )
    .unwrap();
    let target = bin()
        .args(["demo-target", "--listen", "127.0.0.1:41713"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let server = bin()
        .args(["serve", "--config", cfg.to_str().unwrap()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let status = wait_for(41712, "/api/status", |v| {
        v["ingested"].as_u64().unwrap_or(0) > 300 && v["targets"][0]["up"] == true
    });
    assert!(status["series"].as_u64().unwrap() > 50);
    let (st, v) = json(
        41712,
        &format!("/api/query?query={}", enc("count(up{job=\"demo\"})")),
    );
    assert_eq!(st, 200);
    assert_eq!(v["data"]["result"][0]["value"][1], "1");
    assert_eq!(get(41712, "/").status, 200);
    // Take the target away: the next scrapes mark it down.
    reap(target);
    wait_for(41712, "/api/status", |v| v["targets"][0]["up"] == false);
    reap(server);
    assert!(Path::new(&dir.path().join("data/wal")).exists());
}
