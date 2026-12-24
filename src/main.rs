//! The `cepheid` command line.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Parser, Subcommand};

use cepheid::api::{App, parse_time};
use cepheid::config::{Config, ScrapeSection};
use cepheid::db::{Db, Options};
use cepheid::demo::Sim;
use cepheid::error::{Error, Result};
use cepheid::http::{self, Request, Response, ServerConfig};
use cepheid::music::{self, PieceSpec, synth, voices};
use cepheid::query::{self, parse_duration};
use cepheid::scrape::{self, now_ms};

#[derive(Parser)]
#[command(
    name = "cepheid",
    version,
    about = "A metrics database you can listen to."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the database, the scrapers and the web page.
    Serve {
        /// Configuration file.
        #[arg(long, short)]
        config: Option<PathBuf>,
        /// Override the data directory.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Override the listen address.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Run a simulated service that has incidents, and a server scraping it.
    Demo {
        /// Data directory.
        #[arg(long, default_value = "cepheid-demo-data")]
        dir: PathBuf,
    },
    /// Serve only the simulated service's /metrics.
    DemoTarget {
        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:41701")]
        listen: String,
    },
    /// Fill a database with simulated history, as if it had been scraping.
    Simulate {
        /// Data directory.
        #[arg(long, default_value = "data")]
        dir: PathBuf,
        /// Start of the history: now-2h, milliseconds, or an RFC 3339 time.
        #[arg(long, default_value = "now-2h")]
        start: String,
        /// Length of the history, such as 2h.
        #[arg(long, default_value = "2h")]
        duration: String,
        /// Time between scrapes.
        #[arg(long, default_value = "2s")]
        interval: String,
        /// Seed for the simulation.
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
    /// Run one query against a data directory.
    Query {
        /// Data directory.
        #[arg(long, default_value = "data")]
        dir: PathBuf,
        /// The query.
        expr: String,
        /// Evaluation time for an instant query.
        #[arg(long, default_value = "now")]
        time: String,
        /// Start of a range query.
        #[arg(long, requires = "to")]
        from: Option<String>,
        /// End of a range query.
        #[arg(long)]
        to: Option<String>,
        /// Step of a range query.
        #[arg(long, default_value = "15s")]
        step: String,
    },
    /// Render a stored period to a WAV file.
    Render {
        /// Data directory.
        #[arg(long, default_value = "data")]
        dir: PathBuf,
        /// Configuration file, for the queries behind the music.
        #[arg(long, short)]
        config: Option<PathBuf>,
        /// Start of the period.
        #[arg(long)]
        from: String,
        /// End of the period.
        #[arg(long)]
        to: String,
        /// Seconds of music to make from the period.
        #[arg(long, default_value_t = 60.0)]
        duration: f64,
        /// Seconds per bar.
        #[arg(long, default_value_t = 4.0)]
        bar: f64,
        /// Samples per second.
        #[arg(long, default_value_t = 44_100)]
        rate: u32,
        /// Write one channel.
        #[arg(long)]
        mono: bool,
        /// Seconds of reverb tail after the last bar.
        #[arg(long, default_value_t = synth::TAIL_SECS)]
        tail: f64,
        /// Seed mixed into the random choices.
        #[arg(long, default_value_t = 0)]
        seed: u64,
        /// Output WAV file.
        #[arg(long)]
        out: PathBuf,
        /// Also draw the score of the same run as an SVG.
        #[arg(long)]
        svg: Option<PathBuf>,
    },
    /// Used by the crash test: write samples forever and report what is durable.
    #[command(hide = true)]
    CrashWriter {
        /// Data directory.
        #[arg(long)]
        dir: PathBuf,
    },
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("cepheid: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Serve {
            config,
            dir,
            listen,
        } => {
            let mut cfg = load_config(config.as_deref())?;
            if let Some(d) = dir {
                cfg.storage.dir = d.to_string_lossy().into_owned();
            }
            if let Some(l) = listen {
                cfg.server.listen = l;
            }
            serve(cfg)
        }
        Command::Demo { dir } => demo(&dir),
        Command::DemoTarget { listen } => {
            let srv = start_target(&listen)?;
            println!("simulated service at http://{}/metrics", srv.addr());
            park()
        }
        Command::Simulate {
            dir,
            start,
            duration,
            interval,
            seed,
        } => simulate(&dir, &start, &duration, &interval, seed),
        Command::Query {
            dir,
            expr,
            time,
            from,
            to,
            step,
        } => query_cmd(&dir, &expr, &time, from.as_deref(), to.as_deref(), &step),
        Command::Render {
            dir,
            config,
            from,
            to,
            duration,
            bar,
            rate,
            mono,
            tail,
            seed,
            out,
            svg,
        } => {
            let cfg = load_config(config.as_deref())?;
            render(&RenderArgs {
                dir,
                cfg,
                from,
                to,
                duration,
                bar,
                rate,
                mono,
                tail,
                seed,
                out,
                svg,
            })
        }
        Command::CrashWriter { dir } => crash_writer(&dir),
    }
}

fn load_config(path: Option<&Path>) -> Result<Config> {
    path.map_or_else(|| Config::parse(""), Config::load)
}

fn park() -> ! {
    loop {
        std::thread::park();
    }
}

fn server_config(cfg: &Config, bound: &std::net::SocketAddr) -> ServerConfig {
    let mut sc = ServerConfig {
        max_body: cfg.server.max_body_bytes,
        ..ServerConfig::default()
    };
    sc.allowed_hosts
        .extend(cfg.server.allowed_hosts.iter().cloned());
    sc.allowed_hosts.push(bound.ip().to_string());
    sc
}

fn serve(cfg: Config) -> Result<()> {
    let db = Arc::new(Db::open(Path::new(&cfg.storage.dir), cfg.options()?)?);
    let targets = cfg.targets()?;
    let status = scrape::initial_status(&targets);
    let stop = Arc::new(AtomicBool::new(false));
    let _scrapers = scrape::spawn(db.clone(), targets, stop, status.clone());
    let mut app = App::new(db, cfg.signals(), status);
    app.max_push_bytes = cfg.server.max_body_bytes;
    let listener = TcpListener::bind(&cfg.server.listen)?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        eprintln!("warning: {addr} is not a loopback address. The API has no authentication.");
    }
    let sc = server_config(&cfg, &addr);
    let _srv = http::serve(listener, Arc::new(app), sc)?;
    println!(
        "cepheid listening on http://{addr}/ (data in {})",
        cfg.storage.dir
    );
    park()
}

fn start_target(listen: &str) -> Result<http::ServerHandle> {
    let sim = Arc::new(Mutex::new(Sim::new(now_ms(), 1)));
    let handler = move |_: &Request| match sim.lock() {
        Ok(mut s) => {
            s.advance_to(now_ms());
            Response::new(200, "text/plain; version=0.0.4; charset=utf-8", s.render())
        }
        Err(_) => Response::text(500, "simulation poisoned\n"),
    };
    http::serve(
        TcpListener::bind(listen)?,
        Arc::new(handler),
        ServerConfig::default(),
    )
}

fn demo(dir: &Path) -> Result<()> {
    let target = start_target("127.0.0.1:41701")?;
    let mut cfg = Config::parse("")?;
    cfg.storage.dir = dir.to_string_lossy().into_owned();
    cfg.server.listen = "127.0.0.1:41700".into();
    cfg.scrape.push(ScrapeSection {
        job: "demo".into(),
        url: format!("http://{}/metrics", target.addr()),
        interval: "2s".into(),
        timeout: "1500ms".into(),
        max_body_bytes: 1 << 20,
        max_samples: 10_000,
    });
    println!("an incident starts about 75 seconds after launch and repeats every 4 minutes");
    serve(cfg)
}

fn simulate(dir: &Path, start: &str, duration: &str, interval: &str, seed: u64) -> Result<()> {
    let db = Db::open(dir, Options::default())?;
    let now = now_ms();
    let start = parse_time(start, now)?;
    let end = start + parse_duration(duration)?;
    let step = parse_duration(interval)?;
    let mut sim = Sim::new(start, seed);
    let (mut t, mut samples) = (start, 0u64);
    let began = std::time::Instant::now();
    while t <= end {
        sim.advance_to(t);
        let (rep, _) = scrape::ingest_text(
            &db,
            &sim.render(),
            "demo",
            Some("simulated"),
            t,
            false,
            100_000,
        )?;
        samples += rep.accepted;
        t += step;
    }
    db.flush()?;
    let s = db.stats()?;
    println!(
        "wrote {samples} samples in {} series in {:.1}s ({} blocks, {} bytes on disk)",
        s.series,
        began.elapsed().as_secs_f64(),
        s.blocks,
        s.block_bytes
    );
    Ok(())
}

fn query_cmd(
    dir: &Path,
    expr: &str,
    time: &str,
    from: Option<&str>,
    to: Option<&str>,
    step: &str,
) -> Result<()> {
    let db = Db::open(dir, Options::default())?;
    let now = now_ms();
    let e = query::parse(expr)?;
    let (series, ranged) = match (from, to) {
        (Some(f), Some(t)) => {
            let (f, t) = (parse_time(f, now)?, parse_time(t, now)?);
            (
                query::query_range(&db, &e, f, t, parse_duration(step)?)?,
                true,
            )
        }
        _ => (
            query::query_instant(&db, &e, parse_time(time, now)?)?,
            false,
        ),
    };
    if series.is_empty() {
        println!("no data");
    }
    for s in &series {
        if ranged {
            println!("{}", s.labels);
            for (t, v) in &s.points {
                println!("  {t} {v}");
            }
        } else if let Some((_, v)) = s.points.first() {
            println!("{} => {v}", s.labels);
        }
    }
    Ok(())
}

struct RenderArgs {
    dir: PathBuf,
    cfg: Config,
    from: String,
    to: String,
    duration: f64,
    bar: f64,
    rate: u32,
    mono: bool,
    tail: f64,
    seed: u64,
    out: PathBuf,
    svg: Option<PathBuf>,
}

fn render(a: &RenderArgs) -> Result<()> {
    let db = Db::open(&a.dir, a.cfg.options()?)?;
    let now = now_ms();
    let (from, to) = (parse_time(&a.from, now)?, parse_time(&a.to, now)?);
    if to <= from {
        return Err(Error::invalid("--to must be after --from"));
    }
    if !(a.bar >= 0.5 && a.bar <= 30.0 && a.duration >= a.bar && a.tail >= 0.0) {
        return Err(Error::invalid(
            "need 0.5 <= bar <= 30, duration >= bar and tail >= 0",
        ));
    }
    let bars = (a.duration / a.bar).round().max(1.0) as usize;
    let spec = PieceSpec {
        from_ms: from,
        step_ms: ((to - from) / bars as i64).max(1),
        bars,
        bar_secs: a.bar,
        first_bar: 0,
        seed: a.seed,
        baseline: Some((from, to)),
    };
    let signals = a.cfg.signals();
    let score = music::compose(&db, &voices::default_voices(&signals), &signals, &spec)?;
    let audio = synth::render(
        &score.events,
        &synth::RenderOpts {
            rate: a.rate,
            length: Some(score.length() + a.tail),
            reverb: true,
        },
    )?;
    let channels = if a.mono { 1 } else { 2 };
    let file = std::fs::File::create(&a.out)?;
    music::wav::write(
        std::io::BufWriter::new(file),
        a.rate,
        channels,
        &audio.to_pcm16(a.mono),
    )?;
    if let Some(p) = &a.svg {
        std::fs::write(p, music::svg::render(&score, "cepheid"))?;
    }
    let db_of = |x: f64| 20.0 * x.max(1e-9).log10();
    let rms = (audio
        .left
        .iter()
        .chain(&audio.right)
        .map(|x| f64::from(*x).powi(2))
        .sum::<f64>()
        / (audio.left.len() * 2) as f64)
        .sqrt();
    println!(
        "wrote {}: {:.1} s, {} Hz, {} notes in {} bars, peak {:.1} dBFS, rms {:.1} dBFS",
        a.out.display(),
        audio.seconds(),
        a.rate,
        score.events.len(),
        score.bars.len(),
        db_of(f64::from(audio.peak())),
        db_of(rms)
    );
    Ok(())
}

/// Appends a numbered stream of samples and prints `ok <n>` once batch `n` is durable.
/// The stream is a function of the sample index, so a checker can verify any prefix.
fn crash_writer(dir: &Path) -> Result<()> {
    use cepheid::db::Row;
    use cepheid::model::Labels;
    let opts = Options {
        block_span_ms: 20_000,
        ..Options::default()
    };
    let db = Db::open(dir, opts)?;
    let labels: Vec<Labels> = (0..cepheid::crash::SERIES)
        .map(|i| Labels::from_pairs([("__name__", "crash".to_owned()), ("n", i.to_string())]))
        .collect();
    let mut next = cepheid::crash::recovered_batches(&db)?;
    loop {
        let rows: Vec<Row> = cepheid::crash::batch(next)
            .into_iter()
            .map(|(i, t, v)| Row {
                labels: labels[i].clone(),
                t,
                v,
            })
            .collect();
        db.append(&rows)?;
        next += 1;
        println!("ok {next}");
        std::thread::sleep(Duration::from_micros(200));
    }
}
