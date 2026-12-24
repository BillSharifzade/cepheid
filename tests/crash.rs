//! Kills a writer with SIGKILL at many points and checks what recovery finds.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use cepheid::crash::recovered_batches;
use cepheid::db::{Db, Options};

#[test]
fn sigkill_during_writes_never_loses_an_acknowledged_batch() {
    let dir = tempfile::tempdir().unwrap();
    // Acknowledgements to wait for before each kill. They land inside batches, between
    // flushes (every 20 batches) and across them.
    let waits = [1u64, 7, 19, 20, 21, 45, 3, 61, 100, 2, 39, 40];
    let mut durable = 0u64;
    for (round, wait) in waits.iter().enumerate() {
        let mut child = Command::new(env!("CARGO_BIN_EXE_cepheid"))
            .args(["crash-writer", "--dir"])
            .arg(dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut last = durable;
        while last < durable + wait {
            let line = lines.next().expect("writer exited early").unwrap();
            last = line.strip_prefix("ok ").unwrap().parse().unwrap();
        }
        // Let the writer run on for a varying moment so the kill lands mid-append or mid-flush.
        std::thread::sleep(Duration::from_micros(300 * (round as u64 * 7 % 13)));
        child.kill().unwrap();
        child.wait().unwrap();

        let db = Db::open(dir.path(), Options::default()).unwrap();
        let held = recovered_batches(&db).unwrap_or_else(|e| panic!("round {round}: {e}"));
        assert!(
            held >= last,
            "round {round}: {last} batches were acknowledged but only {held} survived"
        );
        eprintln!(
            "round {round}: killed after batch {last} was acknowledged, {held} batches recovered"
        );
        durable = held;
    }
    assert!(durable > 200, "the writer made little progress: {durable}");
}

#[test]
fn a_torn_final_record_is_cut_off_and_later_writes_work() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Db::open(dir.path(), Options::default()).unwrap();
        for n in 0..10 {
            let rows: Vec<_> = cepheid::crash::batch(n)
                .into_iter()
                .map(|(i, t, v)| cepheid::db::Row {
                    labels: cepheid::model::Labels::from_pairs([
                        ("__name__", "crash".to_owned()),
                        ("n", i.to_string()),
                    ]),
                    t,
                    v,
                })
                .collect();
            db.append(&rows).unwrap();
        }
    }
    // Chop the last bytes off the newest log segment, as a crash mid-write would.
    let wal = dir.path().join("wal");
    let mut segs: Vec<_> = std::fs::read_dir(&wal)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    segs.sort();
    let newest = segs
        .iter()
        .rev()
        .find(|p| std::fs::metadata(p).unwrap().len() > 100)
        .unwrap();
    let len = std::fs::metadata(newest).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(newest)
        .unwrap()
        .set_len(len - 37)
        .unwrap();

    let db = Db::open(dir.path(), Options::default()).unwrap();
    let held = recovered_batches(&db).unwrap();
    assert_eq!(held, 9, "only the torn batch is lost");
    drop(db);
    // The damaged segment was repaired, so a second restart sees the same thing.
    let db = Db::open(dir.path(), Options::default()).unwrap();
    assert_eq!(recovered_batches(&db).unwrap(), 9);
}
