//! systemd socket activation for the daemon's loopback listeners.
//!
//! A `.socket` unit owns the listening socket, so it stays open while the
//! service restarts: connections that arrive in the gap (a Twilio webhook
//! mid-deploy) wait in the kernel backlog instead of being refused, and the
//! new process accepts them. Without activation (macOS, a manual run, tests)
//! the listener is bound as before.
//!
//! Only a passed descriptor that is a listening stream socket bound to
//! exactly the configured address is adopted; anything else is left open and
//! untouched, so a stray or mismatched descriptor can never be closed or
//! served on the wrong address.
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::RawFd;

/// First descriptor systemd passes (`SD_LISTEN_FDS_START`).
#[cfg(unix)]
pub const LISTEN_FDS_START: RawFd = 3;

/// Upper bound on `LISTEN_FDS`; the units pass one socket each.
#[cfg(unix)]
const MAX_LISTEN_FDS: usize = 64;

/// Descriptors passed to this process per the sd_listen_fds protocol:
/// `LISTEN_PID` must name `pid` (so an inherited environment in a child is
/// ignored) and `LISTEN_FDS` gives the count starting at fd 3.
#[cfg(unix)]
pub fn activated_fds(get: impl Fn(&str) -> Option<String>, pid: u32) -> Vec<RawFd> {
    let for_us = get("LISTEN_PID").and_then(|v| v.trim().parse::<u32>().ok()) == Some(pid);
    let count = get("LISTEN_FDS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if !for_us || count == 0 || count > MAX_LISTEN_FDS {
        return Vec::new();
    }
    (0..count as RawFd).map(|i| LISTEN_FDS_START + i).collect()
}

/// Adopt the first descriptor in `fds` that listens on `bind`.
#[cfg(unix)]
pub fn adopt_tcp(bind: SocketAddr, fds: &[RawFd]) -> Option<std::net::TcpListener> {
    use std::mem::ManuallyDrop;
    use std::os::fd::FromRawFd;
    fds.iter().copied().find_map(|fd| {
        if fd < 0 || !is_stream_listener(fd) {
            return None;
        }
        // Borrow without taking ownership: a mismatch must not close it.
        let probe = ManuallyDrop::new(unsafe { std::net::TcpListener::from_raw_fd(fd) });
        if probe.local_addr().ok()? != bind {
            return None;
        }
        // systemd passes descriptors without FD_CLOEXEC; the daemon spawns
        // CLI subprocesses that must not inherit (and pin) the listener.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1
        {
            return None;
        }
        Some(ManuallyDrop::into_inner(probe))
    })
}

#[cfg(unix)]
fn is_stream_listener(fd: RawFd) -> bool {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 || stat.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return false;
    }
    let opt = |name| {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                name,
                (&mut value as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        (rc == 0).then_some(value)
    };
    if opt(libc::SO_TYPE) != Some(libc::SOCK_STREAM) {
        return false;
    }
    match opt(libc::SO_ACCEPTCONN) {
        // BSDs report a set boolean option as its flag bit, Linux as 1.
        Some(listening) => listening != 0,
        // macOS has no SO_ACCEPTCONN (ENOPROTOOPT): accept a stream socket
        // with no peer; the caller still requires the exact bound address.
        None => {
            let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            let rc = unsafe {
                libc::getpeername(
                    fd,
                    (&mut addr as *mut libc::sockaddr_storage).cast(),
                    &mut len,
                )
            };
            rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOTCONN)
        }
    }
}

/// The listener for `bind`: the socket systemd passed, else a fresh bind.
pub async fn tcp_listener(bind: SocketAddr) -> io::Result<tokio::net::TcpListener> {
    #[cfg(unix)]
    {
        let fds = activated_fds(|k| std::env::var(k).ok(), std::process::id());
        if let Some(listener) = adopt_tcp(bind, &fds) {
            listener.set_nonblocking(true)?;
            tracing::info!(%bind, "listener adopted from systemd socket activation");
            return tokio::net::TcpListener::from_std(listener);
        }
        if !fds.is_empty() {
            tracing::warn!(%bind, passed = fds.len(), "socket activation passed no listener for this address; binding");
        }
    }
    tokio::net::TcpListener::bind(bind).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::fd::{AsRawFd, IntoRawFd};

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn fd_is_open(fd: RawFd) -> bool {
        unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
    }

    #[test]
    fn fds_follow_listen_pid_and_count() {
        assert_eq!(
            activated_fds(env(&[("LISTEN_PID", "42"), ("LISTEN_FDS", "2")]), 42),
            vec![3, 4]
        );
    }

    #[test]
    fn fds_meant_for_another_process_are_ignored() {
        assert!(activated_fds(env(&[("LISTEN_PID", "41"), ("LISTEN_FDS", "1")]), 42).is_empty());
    }

    #[test]
    fn missing_or_malformed_activation_env_yields_nothing() {
        assert!(activated_fds(env(&[]), 42).is_empty());
        assert!(activated_fds(env(&[("LISTEN_FDS", "1")]), 42).is_empty());
        assert!(activated_fds(env(&[("LISTEN_PID", "42"), ("LISTEN_FDS", "x")]), 42).is_empty());
        assert!(activated_fds(env(&[("LISTEN_PID", "42"), ("LISTEN_FDS", "0")]), 42).is_empty());
        // A count that would run past any sane descriptor table is refused.
        assert!(
            activated_fds(env(&[("LISTEN_PID", "42"), ("LISTEN_FDS", "100000")]), 42).is_empty()
        );
    }

    #[test]
    fn adopts_the_listener_bound_to_the_configured_address() {
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let wanted = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = wanted.local_addr().unwrap();
        let other_fd = other.as_raw_fd();
        let wanted_fd = wanted.into_raw_fd();

        let adopted = adopt_tcp(addr, &[other_fd, wanted_fd]).expect("adopted");
        assert_eq!(adopted.local_addr().unwrap(), addr);
        assert_eq!(adopted.as_raw_fd(), wanted_fd);
        // The mismatched listener is still open and still ours.
        assert!(fd_is_open(other_fd));
        assert_eq!(other.local_addr().unwrap().ip(), addr.ip());
    }

    #[test]
    fn non_listening_and_non_socket_descriptors_are_left_untouched() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let connected_server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = connected_server.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp_addr = udp.local_addr().unwrap();

        // A connected stream shares the port's IP but is not listening.
        assert!(adopt_tcp(
            client.local_addr().unwrap(),
            &[file.as_raw_fd(), client.as_raw_fd()]
        )
        .is_none());
        // A datagram socket on the exact address is not a stream listener.
        assert!(adopt_tcp(udp_addr, &[udp.as_raw_fd()]).is_none());
        assert!(fd_is_open(file.as_raw_fd()));
        assert!(fd_is_open(client.as_raw_fd()));
        assert!(fd_is_open(udp.as_raw_fd()));
        // A closed descriptor number is skipped, not an error.
        assert!(adopt_tcp(addr, &[-1, 1_000_000]).is_none());
    }

    #[test]
    fn adopted_listener_is_close_on_exec() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fd = listener.into_raw_fd();
        // systemd hands descriptors over without FD_CLOEXEC.
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        let adopted = adopt_tcp(addr, &[fd]).expect("adopted");
        let flags = unsafe { libc::fcntl(adopted.as_raw_fd(), libc::F_GETFD) };
        assert!(
            flags & libc::FD_CLOEXEC != 0,
            "spawned CLIs must not inherit the listener"
        );
    }

    #[tokio::test]
    async fn adopted_listener_serves_connections_queued_before_adoption() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fd = listener.into_raw_fd();
        // A caller connects while no process is accepting (the restart gap).
        let client =
            std::net::TcpStream::connect(addr).expect("queued in the backlog, not refused");
        let adopted = adopt_tcp(addr, &[fd]).expect("adopted");
        adopted.set_nonblocking(true).unwrap();
        let tokio_listener = tokio::net::TcpListener::from_std(adopted).unwrap();
        let (_, peer) =
            tokio::time::timeout(std::time::Duration::from_secs(5), tokio_listener.accept())
                .await
                .expect("accepted in time")
                .unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
    }

    #[tokio::test]
    async fn without_activation_the_address_is_bound() {
        // No LISTEN_* in the test environment: falls back to a fresh bind.
        let listener = tcp_listener("127.0.0.1:0".parse().unwrap()).await.unwrap();
        assert!(listener.local_addr().unwrap().port() != 0);
    }
}
