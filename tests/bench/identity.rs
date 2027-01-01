// Used only in the paired temporary build. One current-thread test plays
// one recording at a time. Check FFmpeg's exact output before lossy Opus.
thread_local! {
    static EXPECTED: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn expect(frame: &[u8]) {
    EXPECTED.with_borrow_mut(|expected| {
        expected.clear();
        expected.extend_from_slice(frame);
    });
}

pub fn check(bytes: &[u8]) {
    EXPECTED.with_borrow(|expected| assert!(bytes == expected, "wrong decoded PCM"));
}
