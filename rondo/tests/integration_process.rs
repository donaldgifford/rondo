//! A store shared between real processes: a writer that is paused in the
//! middle of a row, a writer that is killed there, a recovery that is killed
//! part of the way through, and several processes creating one store at
//! once.
//!
//! The other process is this test binary, started again with a role in the
//! environment. The two sides keep in step with lines on pipes: the child
//! says where it is and then waits to be told to go on. Nothing here sleeps
//! or depends on timing.

#![cfg(not(miri))]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use rondo::error::StoreError;
use rondo::lease::WriterLease;
use rondo::schema::{LabelMatcher, SchemaConfig, TierConfig};
use rondo::slab::{Slab, SlabView};
use rondo::{RondoError, SeriesHandle, Store, StoreReader};
use tempfile::tempdir;

const ROLE: &str = "RONDO_TEST_ROLE";
const STORE: &str = "RONDO_TEST_STORE";
const STOP_AT: &str = "RONDO_TEST_STOP_AT";

const SECOND: u64 = 1_000_000_000;
/// A multiple of ten seconds, so that second `n` lands in slot `n`.
const BASE: u64 = 1_640_000_000 * SECOND;
/// The slot the interrupted write is in: five intervals after the cursor.
const PENDING: u32 = 7;

/// Ten slots of one second, two columns.
fn schemas() -> Vec<SchemaConfig> {
    vec![SchemaConfig {
        name: "cpu".to_string(),
        label_matcher: LabelMatcher::any(),
        tiers: vec![TierConfig {
            interval: Duration::from_secs(1),
            retention: Duration::from_secs(10),
            consolidation_fn: None,
        }],
        max_series: 2,
    }]
}

fn slab_path(store: &Path) -> PathBuf {
    store.join("schema_0").join("tier_0.slab")
}

// ---------------------------------------------------------------------------
// The child's side.
// ---------------------------------------------------------------------------

/// Tells the parent where the child is.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "@{line}").unwrap();
    out.flush().unwrap();
}

/// Waits for the parent to say go on. If the parent is gone, so is the
/// child: it must not carry on past a barrier nobody opened.
fn wait() {
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line).unwrap();
    if read == 0 {
        std::process::exit(3);
    }
}

/// Not a test of its own: what this binary does when it is started as the
/// other process. Without a role it does nothing.
#[test]
fn child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let store = PathBuf::from(std::env::var(STORE).unwrap());

    match role.as_str() {
        // Starts a row in slot 7 and stops with the timestamp and the first
        // of two values stored.
        "pause" => {
            let lease = WriterLease::acquire(&store).unwrap();
            let mut slab = Slab::open(slab_path(&store), &lease).unwrap();
            let mut slot = slab.begin_write(PENDING).unwrap();
            slot.clear(2);
            slot.set_timestamp(BASE + u64::from(PENDING) * SECOND);
            slot.set_value(0, 70.0);
            say("paused");
            wait();
            slot.set_value(1, 71.0);
            slot.make_newest();
            slot.commit();
            say("committed");
            wait();
        }
        // Recovers the slab, stopping before the store numbered STOP_AT.
        "recover" => {
            let stop_at: u32 = std::env::var(STOP_AT).unwrap().parse().unwrap();
            let lease = WriterLease::acquire(&store).unwrap();
            let mut stores = 0;
            let mut gate = || {
                if stores == stop_at {
                    say("stopped");
                    // Never returns: the parent kills the process here.
                    loop {
                        wait();
                    }
                }
                stores += 1;
                true
            };
            Slab::open_with_recovery_gate(slab_path(&store), &lease, &mut gate).unwrap();
            say("recovered");
            wait();
        }
        // Creates the store, when told to, and says how that went.
        "create" => {
            say("ready");
            wait();
            match Store::open(&store, schemas()) {
                Ok(held) => {
                    say("won");
                    wait();
                    drop(held);
                }
                Err(RondoError::Store(StoreError::WriterAlreadyActive { .. })) => say("refused"),
                Err(other) => say(&format!("failed {other}")),
            }
        }
        other => panic!("unknown role {other}"),
    }
}

// ---------------------------------------------------------------------------
// The parent's side.
// ---------------------------------------------------------------------------

/// Held by each test here for as long as it runs, so that they run one at a
/// time even when the harness runs tests as threads of one process.
///
/// The lock on a store belongs to the open file, not to the descriptor. A
/// child process starts as a copy of its parent, with a copy of every
/// descriptor, and keeps them until it executes its own program. So while
/// one thread is starting a child, that child briefly holds the lock of a
/// store another thread has open, and goes on holding it after that thread
/// has dropped its `Store`. A process started just then is refused. Seen
/// on the ARM64 runner; a store's writer does not start processes while
/// another thread of it hands the store over, but four tests in one process
/// do.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn alone() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Process {
    child: std::process::Child,
    output: BufReader<std::process::ChildStdout>,
    input: Option<std::process::ChildStdin>,
}

impl Process {
    fn start(role: &str, store: &Path, stop_at: Option<u32>) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "child", "--nocapture", "--test-threads=1"])
            .env(ROLE, role)
            .env(STORE, store)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(stop_at) = stop_at {
            command.env(STOP_AT, stop_at.to_string());
        }
        let mut child = command.spawn().unwrap();
        Self {
            output: BufReader::new(child.stdout.take().unwrap()),
            input: child.stdin.take(),
            child,
        }
    }

    /// Blocks until the child says where it is.
    fn heard(&mut self) -> String {
        loop {
            let mut line = String::new();
            let read = self.output.read_line(&mut line).unwrap();
            assert!(read != 0, "the child ended without saying anything more");
            // Everything else on the pipe is the test harness talking, and
            // its "test child ... " comes before the child's first line
            // without a line break.
            if let Some((_, said)) = line.trim_end().split_once('@') {
                return said.to_string();
            }
        }
    }

    /// Lets the child past the barrier it is waiting at.
    fn go_on(&mut self) {
        let input = self.input.as_mut().unwrap();
        input.write_all(b"\n").unwrap();
        input.flush().unwrap();
    }

    /// Ends the child where it stands: SIGKILL, and it is reaped before this
    /// returns, so its lock is gone.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// Lets the child run to its end.
    fn finish(mut self) {
        self.go_on();
        self.end();
    }

    /// Waits for a child that has nothing left to wait for.
    fn end(mut self) {
        drop(self.input.take());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "child ended with {status}");
    }
}

/// A store with rows in slots 0, 1 and 2, so the cursor is at 2.
fn three_rows(store: &Path) -> [SeriesHandle; 2] {
    let mut writer = Store::open(store, schemas()).unwrap();
    let first = writer.register("first", &[]).unwrap();
    let second = writer.register("second", &[]).unwrap();
    for i in 0..3u32 {
        let entries = [(first, f64::from(i)), (second, f64::from(i) + 0.5)];
        writer
            .record_batch(&entries, BASE + u64::from(i) * SECOND)
            .unwrap();
    }
    [first, second]
}

fn committed_rows(offset: f64) -> Vec<(u64, f64)> {
    (0..3u32)
        .map(|i| (BASE + u64::from(i) * SECOND, f64::from(i) + offset))
        .collect()
}

/// What a reader in this process gets for one series, and how many slots it
/// had to leave out.
fn read(reader: &StoreReader, handle: SeriesHandle) -> (Vec<(u64, f64)>, u32) {
    let mut result = reader.query(handle, 0, 1, u64::MAX).unwrap();
    let points: Vec<_> = result.by_ref().collect();
    (points, result.contended())
}

/// The slab's bytes without the two fields every write changes: the
/// sequence and the pending slot.
fn settled_bytes(store: &Path) -> Vec<u8> {
    let mut bytes = std::fs::read(slab_path(store)).unwrap();
    bytes[40..52].fill(0);
    bytes
}

fn assert_refused(result: rondo::Result<Store>) {
    match result {
        Err(RondoError::Store(StoreError::WriterAlreadyActive { .. })) => {}
        Err(other) => panic!("expected a refused second writer, got {other}"),
        Ok(_) => panic!("a second writer was let in"),
    }
}

/// Leaves a store with a write to slot 7 that will never finish, and checks
/// that it is what it is meant to be.
fn killed_in_slot_seven(store: &Path) {
    let mut writer = Process::start("pause", store, None);
    assert_eq!(writer.heard(), "paused");
    writer.kill();

    let slab = SlabView::open(slab_path(store)).unwrap();
    let view = slab.view();
    assert_eq!(view.write_seq() & 1, 1, "the write is still open");
    assert_eq!(view.pending_slot(), PENDING);
    assert_eq!(view.write_cursor(), 2);
    // Half a row is really there: the timestamp and one value of two.
    assert_eq!(
        view.read_timestamp(PENDING),
        BASE + u64::from(PENDING) * SECOND
    );
    assert_eq!(view.read_value(PENDING, 0).to_bits(), 70.0f64.to_bits());
    assert!(view.read_value(PENDING, 1).is_nan());
}

#[test]
fn a_paused_writer_is_contention_and_then_a_whole_row() {
    let _alone = alone();
    let dir = tempdir().unwrap();
    let store = dir.path().join("store");
    let [first, second] = three_rows(&store);
    let reader = StoreReader::open(&store).unwrap();
    assert_eq!(read(&reader, first), (committed_rows(0.0), 0));

    let mut writer = Process::start("pause", &store, None);
    assert_eq!(writer.heard(), "paused");

    // The writer stands in the middle of a row. A reader cannot tell which
    // slot it is in, so it reports every slot as contended and returns no
    // point: above all not the half-written one.
    for handle in [first, second] {
        let (points, contended) = read(&reader, handle);
        assert_eq!(points, vec![], "nothing is guessed");
        assert_eq!(contended, 10, "every slot is reported");
    }

    // The store has a writer, so nobody else may be one. Readers may come
    // and go.
    assert_refused(Store::open_existing(&store));
    assert_refused(Store::open(&store, schemas()));
    let late = StoreReader::open(&store).unwrap();
    assert_eq!(read(&late, first).1, 10);

    writer.go_on();
    assert_eq!(writer.heard(), "committed");

    // The same readers, without reopening anything, now see the row whole:
    // its timestamp with both of its values.
    let at = BASE + u64::from(PENDING) * SECOND;
    for reader in [&reader, &late] {
        let mut expected = committed_rows(0.0);
        expected.push((at, 70.0));
        assert_eq!(read(reader, first), (expected, 0));
        let mut expected = committed_rows(0.5);
        expected.push((at, 71.0));
        assert_eq!(read(reader, second), (expected, 0));
    }

    // Still refused: the writer is alive, only idle.
    assert_refused(Store::open_existing(&store));
    writer.finish();

    let reopened = Store::open_existing(&store).unwrap();
    assert_eq!(reopened.tier_info(0, 0).unwrap().newest_timestamp, Some(at));
}

#[test]
fn a_killed_writer_costs_its_own_row_and_nothing_else() {
    let _alone = alone();
    let dir = tempdir().unwrap();
    let store = dir.path().join("store");
    let [first, second] = three_rows(&store);
    let before = settled_bytes(&store);
    let reader = StoreReader::open(&store).unwrap();

    killed_in_slot_seven(&store);

    // Nobody is writing, but nothing in the file says so. The reader keeps
    // reporting contention; it does not decide on its own that the writer
    // is gone and hand out what was left behind.
    for _ in 0..3 {
        assert_eq!(read(&reader, first), (vec![], 10));
        assert_eq!(read(&reader, second), (vec![], 10));
    }

    // The process died, so its lock is free: the next writer gets in, and
    // opening the store undoes the row that was being written.
    let mut writer = Store::open_existing(&store).unwrap();

    let slab = SlabView::open(slab_path(&store)).unwrap();
    let view = slab.view();
    assert_eq!(view.write_seq() & 1, 0);
    assert_eq!(view.write_cursor(), 2, "the cursor did not move to slot 7");
    assert_eq!(view.read_timestamp(PENDING), 0);
    assert!(view.read_value(PENDING, 0).is_nan());
    // Slot 7 was empty before and is empty again; every other byte of the
    // slab is as it was: slots 0 to 2, the six that were never written, the
    // series directory and the rest of the header.
    assert_eq!(settled_bytes(&store), before);

    assert_eq!(read(&reader, first), (committed_rows(0.0), 0));
    assert_eq!(read(&reader, second), (committed_rows(0.5), 0));

    // And the store goes on from there.
    let at = BASE + u64::from(PENDING) * SECOND;
    writer.record(first, 7.0, at).unwrap();
    let mut expected = committed_rows(0.0);
    expected.push((at, 7.0));
    assert_eq!(read(&reader, first), (expected, 0));
    assert_eq!(read(&reader, second), (committed_rows(0.5), 0));
}

#[test]
fn a_recovery_that_is_killed_is_finished_by_the_next_writer() {
    let _alone = alone();
    let mut stopped_at = Vec::new();

    // Kill the recovery before its first store, before its second, and so
    // on, until one gets all the way through.
    for stop_at in 0.. {
        let dir = tempdir().unwrap();
        let store = dir.path().join("store");
        let [first, second] = three_rows(&store);
        let before = settled_bytes(&store);
        let reader = StoreReader::open(&store).unwrap();
        killed_in_slot_seven(&store);

        let mut recovery = Process::start("recover", &store, Some(stop_at));
        let said = recovery.heard();
        if said == "recovered" {
            recovery.finish();
            break;
        }
        assert_eq!(said, "stopped", "store {stop_at}");
        stopped_at.push(stop_at);

        // Part of the way through: the recovering process is the writer,
        // and to a reader the write is still open.
        assert_refused(Store::open_existing(&store));
        assert_eq!(read(&reader, first), (vec![], 10), "store {stop_at}");
        recovery.kill();
        assert_eq!(read(&reader, first), (vec![], 10), "store {stop_at}");

        // Whatever the first recovery had done, the second ends in the same
        // place.
        let writer = Store::open_existing(&store).unwrap();
        assert_eq!(settled_bytes(&store), before, "store {stop_at}");
        assert_eq!(read(&reader, first), (committed_rows(0.0), 0));
        assert_eq!(read(&reader, second), (committed_rows(0.5), 0));
        drop(writer);
    }

    // A timestamp, two values, the cursor and the sequence: the recovery has
    // at least that many places to die in, and each was tried.
    assert!(stopped_at.len() >= 5, "only stopped at {stopped_at:?}");
}

#[test]
fn one_of_several_processes_creates_the_store() {
    let _alone = alone();
    for round in 0..5 {
        let dir = tempdir().unwrap();
        let store = dir.path().join("store");

        // All of them are started and standing at the line before any is
        // let go.
        let mut processes: Vec<_> = (0..4)
            .map(|_| Process::start("create", &store, None))
            .collect();
        for process in &mut processes {
            assert_eq!(process.heard(), "ready");
        }
        for process in &mut processes {
            process.go_on();
        }

        let mut winner = None;
        for mut process in processes {
            match process.heard().as_str() {
                "won" => {
                    assert!(
                        winner.is_none(),
                        "round {round}: two processes created the store"
                    );
                    winner = Some(process);
                }
                "refused" => process.end(),
                other => panic!("round {round}: {other}"),
            }
        }
        let winner = winner.expect("nobody created the store");

        // The winner still holds it, and what it made is a whole store.
        assert_refused(Store::open(&store, schemas()));
        let reader = StoreReader::open(&store).unwrap();
        assert_eq!(reader.schemas().len(), 1);
        assert_eq!(reader.tier_info(0, 0).unwrap().slot_count, 10);

        winner.finish();
        let mut writer = Store::open(&store, schemas()).unwrap();
        let handle = writer.register("first", &[]).unwrap();
        writer.record(handle, 1.0, BASE).unwrap();
    }
}
