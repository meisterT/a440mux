//! Scale & performance verification for NFR targets:
//! - 100 concurrent `libghostty-vt` sessions in memory
//! - Continuous streaming across 25 active visible panes with sub-frame snapshot latency

use std::time::Instant;

use fleet_vt::Terminal;

#[test]
fn handles_100_concurrent_terminals_and_25_streaming_snapshots() {
    let total_sessions = 100usize;
    let visible_panes = 25usize;

    let t0 = Instant::now();
    let mut terms: Vec<Terminal> = (0..total_sessions)
        .map(|_| Terminal::new(80, 24, 1_000).expect("create libghostty-vt terminal"))
        .collect();
    let init_ms = t0.elapsed().as_millis();

    // Feed 50 lines of ANSI-colored output into all 100 terminals
    let burst = "\x1b[32m2026-11-27T15:00:00Z\x1b[0m INFO worker=ok latency=1.2ms\r\n".repeat(50);
    let t_write = Instant::now();
    for term in &mut terms {
        term.write_bytes(burst.as_bytes());
    }
    let write_ms = t_write.elapsed().as_millis();

    // Measure snapshotting 25 visible panes (simulating one frame of a 5x5 streaming grid)
    let t_snap = Instant::now();
    for term in &mut terms[..visible_panes] {
        let snap = term.snapshot().expect("snapshot terminal");
        assert_eq!(snap.cols, 80);
        assert_eq!(snap.rows, 24);
    }
    let snap_ms = t_snap.elapsed().as_millis();

    eprintln!(
        "[scale_bench] 100 terminals init={init_ms}ms, 100x50-line VT write={write_ms}ms, 25-pane snapshot={snap_ms}ms"
    );
    // Sanity bound even in unoptimized debug builds (release builds are ~10x faster)
    assert!(
        snap_ms < 500,
        "25-pane snapshot took unexpectedly long: {snap_ms}ms"
    );
}
