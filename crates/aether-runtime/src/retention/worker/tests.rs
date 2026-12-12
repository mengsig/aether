use super::*;
use aether_store::StoreError;
use std::sync::mpsc;

#[test]
fn reclaim_runs_beyond_the_old_sweep_limit_and_stops_at_zero() {
    const PAGE_BYTES: u64 = 4096;
    const OLD_SWEEP_BYTES: u64 = 512 * 1024 * 1024;
    const BURST_PAGES: u64 = OLD_SWEEP_BYTES / PAGE_BYTES;
    let mut bursts = [BURST_PAGES, BURST_PAGES, BURST_PAGES, 0].into_iter();
    let reclaimed = reclaim_free_pages(
        &CancellationToken::new(),
        || Ok(bursts.next().expect("no burst after zero")),
        Duration::ZERO,
    )
    .expect("reclaim");
    assert!(reclaimed * PAGE_BYTES > OLD_SWEEP_BYTES);
    assert_eq!(reclaimed, 3 * BURST_PAGES);
    assert_eq!(bursts.len(), 0, "reclaim must run until it gets zero");
}

#[test]
fn reclaim_stops_and_propagates_a_store_error() {
    let mut bursts = [Ok(7), Err(StoreError::Corrupt("reclaim failed".into()))].into_iter();
    let error = reclaim_free_pages(
        &CancellationToken::new(),
        || bursts.next().expect("no burst after an error"),
        Duration::ZERO,
    )
    .expect_err("the second burst fails");
    assert!(matches!(error, StoreError::Corrupt(message) if message == "reclaim failed"));
    assert_eq!(bursts.len(), 0, "reclaim must reach the failing burst");
}

#[test]
fn reclaim_exits_promptly_when_shutdown_interrupts_the_pause() {
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let (started, first_burst) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut started = Some(started);
        let reclaimed = reclaim_free_pages(
            &worker_shutdown,
            || {
                started
                    .take()
                    .expect("only the first burst should run")
                    .send(())
                    .expect("test waits for first burst");
                Ok(7)
            },
            RECLAIM_PAUSE,
        );
        finished.send(reclaimed).expect("test waits for the result");
    });
    first_burst
        .recv_timeout(Duration::from_secs(2))
        .expect("first burst begins");
    assert!(matches!(
        result.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    shutdown.cancel();
    let reclaimed = result
        .recv_timeout(Duration::from_secs(2))
        .expect("shutdown interrupts the pause")
        .expect("reclaim");
    assert_eq!(reclaimed, 7);
    worker.join().expect("reclaim loop completes");
}
