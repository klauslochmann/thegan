//! Helpers shared by unit tests.

/// Tests that need a failing write run their critical step in a child copy of
/// the test binary with a small file size limit (`RLIMIT_FSIZE`), which makes
/// a write fail part-way exactly like a full disk. `SIGXFSZ` is ignored so the
/// write returns an error instead of killing the child.
#[cfg(target_os = "linux")]
pub(crate) mod full_disk {
    const PAYLOAD_ENV: &str = "THEGAN_TEST_FULL_DISK_PAYLOAD";

    #[repr(C)]
    struct Rlimit {
        cur: u64,
        max: u64,
    }
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
    }
    const RLIMIT_FSIZE: i32 = 1;
    const SIGXFSZ: i32 = 25;
    const SIG_IGN: usize = 1;

    /// In the child: limit file sizes to `limit` bytes, run `step` with the
    /// payload the parent passed, and return `true` (the test returns then).
    /// In the parent: return `false` without doing anything.
    pub(crate) fn child(limit: u64, step: impl FnOnce(&str)) -> bool {
        let Ok(payload) = std::env::var(PAYLOAD_ENV) else {
            return false;
        };
        // SAFETY: plain libc calls on a pointer to a local.
        unsafe {
            signal(SIGXFSZ, SIG_IGN);
            assert_eq!(
                setrlimit(
                    RLIMIT_FSIZE,
                    &Rlimit {
                        cur: limit,
                        max: limit
                    }
                ),
                0
            );
        }
        step(&payload);
        true
    }

    /// In the parent: run `test` (its full path) again as a child, passing
    /// `payload`, and wait for it.
    pub(crate) fn run(test: &str, payload: &str) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(PAYLOAD_ENV, payload)
            .status()
            .unwrap();
        assert!(status.success(), "the child test process failed");
    }
}
