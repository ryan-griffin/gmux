//! Fixtures shared by unit tests.
use std::os::fd::{AsFd, AsRawFd};

/// Create an empty directory, which the test removes when it finishes.
pub(crate) fn test_directory() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "gmux-test-{}",
        gmux_platform::unix::identity::daemon_id().unwrap()
    ));
    std::fs::create_dir(&path).unwrap();
    path
}

/// Deterministic bytes that do not compress.
pub(crate) fn noise() -> impl Iterator<Item = u32> {
    std::iter::successors(Some(1u32), |&seed| {
        let mut next = seed;
        next ^= next << 13;
        next ^= next >> 17;
        next ^= next << 5;
        Some(next)
    })
    .skip(1)
}

pub(crate) fn set_send_buffer(socket: &impl AsFd, bytes: libc::c_int) {
    let status = unsafe {
        libc::setsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const bytes).cast(),
            size_of_val(&bytes) as libc::socklen_t,
        )
    };
    assert_eq!(status, 0);
}
