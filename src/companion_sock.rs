//! Companion channel on a Unix socket.
//!
//! The directory is `$XDG_RUNTIME_DIR/hypermesh` (mode 0700) and the socket is
//! `companion.sock` (mode 0600). `HYPERMESH_RUNTIME_DIR` replaces the directory.
//! When `XDG_RUNTIME_DIR` is unset the directory is
//! `$XDG_STATE_HOME/hypermesh/run`, or `$HOME/.local/state/hypermesh/run`.
//! Both ends check `SO_PEERCRED` and continue only when the peer uid is this
//! user. `control.sock` in the same directory serves the control API and does
//! not lift a user pause. The companion copy of the path choice in
//! `hypermesh-companion` must stay the same.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use tokio::net::{UnixListener, UnixStream};
use tower::ServiceExt;

pub use crate::local_runtime::{SOCKET_NAME, CONTROL_SOCKET_NAME,
    runtime_dir, runtime_dir_from, socket_file, control_socket_file, api_token_file, read_api_token};

/// True when `Authorization` is `Bearer` plus the expected token.
/// The byte compare does not stop at the first mismatch. An empty expected
/// token never matches.
pub fn bearer_matches(expected: &str, header: Option<&str>) -> bool {
    let presented = match header.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .unwrap_or(""),
        None => "",
    };
    constant_time_eq(expected.as_bytes(), presented.as_bytes()) && !expected.is_empty()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let n = left.len().max(right.len());
    let mut index = 0;
    while index < n {
        let a = if index < left.len() { left[index] } else { 0 };
        let b = if index < right.len() { right[index] } else { 0 };
        diff |= usize::from(a ^ b);
        index += 1;
    }
    diff == 0
}

/// 32 bytes from `/dev/urandom`, hex encoded. Written mode 0600.
pub fn write_api_token(dir: &Path) -> io::Result<String> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let token = hex_encode(&bytes);
    let path = api_token_file(dir);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    enforce_private(&path, 0o600)?;
    Ok(token)
}

pub fn remove_api_token(dir: &Path) -> io::Result<()> {
    match fs::remove_file(api_token_file(dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Owner is this user and group/other have no bits.
pub fn access_is_private(owner: u32, ours: u32, mode: u32) -> bool {
    owner == ours && mode & 0o077 == 0
}

pub fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn peer_uid(fd: &impl AsRawFd) -> io::Result<u32> {
    crate::local_peer::uid(fd)
}

pub fn peer_is_current_user(fd: &impl AsRawFd) -> bool {
    admit(peer_uid(fd).ok(), current_uid())
}

/// A peer that is not this user is dropped before any request bytes are read.
pub fn admit(peer: Option<u32>, ours: u32) -> bool {
    peer == Some(ours)
}

pub fn prepare_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    enforce_private(dir, 0o700)
}

/// True when a process is accepting connections on this socket. A leftover
/// file from a crashed visor does not count.
pub fn unix_socket_listening(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// Held for the visor's lifetime. Dropping the file releases the lock.
#[derive(Debug)]
pub struct RuntimeLock {
    _file: fs::File,
}

/// Exclusive non-blocking lock on `companion.lock` in the runtime directory.
/// A second visor fails with `visor already running` before it can replace
/// the socket.
pub fn lock_runtime(dir: &Path) -> io::Result<RuntimeLock> {
    let path = dir.join("companion.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        let code = err.raw_os_error();
        let blocked = code == Some(libc::EAGAIN) || code == Some(libc::EWOULDBLOCK);
        if blocked {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "visor already running",
            ));
        }
        return Err(err);
    }
    let _ = enforce_private(&path, 0o600);
    Ok(RuntimeLock { _file: file })
}

pub async fn bind(dir: &Path) -> io::Result<UnixListener> {
    bind_named(dir, SOCKET_NAME).await
}

pub async fn bind_control(dir: &Path) -> io::Result<UnixListener> {
    bind_named(dir, CONTROL_SOCKET_NAME).await
}

pub async fn bind_named(dir: &Path, name: &str) -> io::Result<UnixListener> {
    let path = dir.join(name);
    if unix_socket_listening(&path) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "visor already running",
        ));
    }
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(&path)?;
    enforce_private(&path, 0o600)?;
    Ok(listener)
}

/// `EMFILE` and its cousins are temporary. A dead listener is not.
pub fn accept_is_transient(err: &io::Error) -> bool {
    const CODES: &[i32] = &[
        libc::EMFILE,
        libc::ENFILE,
        libc::ENOBUFS,
        libc::ENOMEM,
        libc::EINTR,
        libc::ECONNABORTED,
        libc::EAGAIN,
    ];
    if let Some(code) = err.raw_os_error() {
        if CODES.contains(&code) || code == libc::EWOULDBLOCK {
            return true;
        }
    }
    matches!(
        err.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::OutOfMemory
    )
}

/// Accept on a private socket. `role` is only the log label (`companion` or
/// `control`). Both roles drop a peer whose uid is not this process.
/// `stop` ends the loop before the next accept. A dropped sender does too.
pub async fn accept_loop(
    listener: UnixListener,
    app: axum::Router,
    role: &'static str,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> io::Result<()> {
    let mut pause = Duration::from_millis(10);
    loop {
        tokio::select! {
            biased;
            // The watch guard has to die inside this future. Leaving it in
            // the select output makes the accept arm, which sleeps, not Send.
            _ = async {
                let _ = stop.wait_for(|stop| *stop).await;
            } => return Ok(()),
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        pause = Duration::from_millis(10);
                        if !peer_is_current_user(&stream) {
                            eprintln!(
                                "hypermesh-visor: refused a {role} socket peer that is not this user"
                            );
                            continue;
                        }
                        let app = app.clone();
                        tokio::spawn(async move {
                            serve_one(stream, app).await;
                        });
                    }
                    Err(err) if accept_is_transient(&err) => {
                        eprintln!("hypermesh-visor: {role} accept: {err}");
                        tokio::time::sleep(pause).await;
                        pause = (pause * 2).min(Duration::from_secs(1));
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

async fn serve_one(stream: UnixStream, app: axum::Router) {
    let io = TokioIo::new(stream);
    let service = hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
        let app = app.clone();
        async move {
            let request = request.map(Body::new);
            let response = app
                .oneshot(request)
                .await
                .unwrap_or_else(|err| match err {});
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    let _ = Builder::new(TokioExecutor::new())
        .http1_only()
        .serve_connection(io, service)
        .await;
}

fn enforce_private(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path)?;
    let ours = current_uid();
    if meta.uid() != ours {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "companion socket path is not owned by this user",
        ));
    }
    let mut perms = meta.permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms)?;
    let meta = fs::metadata(path)?;
    let now = meta.permissions().mode() & 0o777;
    if !access_is_private(meta.uid(), ours, now) || now != mode {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "companion socket path is not private",
        ));
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_dir_prefers_the_override_then_xdg_then_state() {
        assert_eq!(
            runtime_dir_from(Some("/tmp/hm"), Some("/run/user/7"), None, None).unwrap(),
            PathBuf::from("/tmp/hm")
        );
        assert_eq!(
            runtime_dir_from(
                Some("  "),
                Some("/run/user/7"),
                Some("/state"),
                Some("/home/u")
            )
            .unwrap(),
            PathBuf::from("/run/user/7/hypermesh")
        );
        assert_eq!(
            runtime_dir_from(None, None, Some("/state"), Some("/home/u")).unwrap(),
            PathBuf::from("/state/hypermesh/run")
        );
        assert_eq!(
            runtime_dir_from(None, None, Some(" "), Some("/home/u")).unwrap(),
            PathBuf::from("/home/u/.local/state/hypermesh/run")
        );
        assert!(runtime_dir_from(None, None, None, None).is_err());
        let long = "a".repeat(120);
        assert!(runtime_dir_from(Some(&long), None, None, None).is_err());
    }

    #[test]
    fn a_foreign_or_unreadable_peer_is_refused() {
        assert!(admit(Some(10), 10));
        assert!(!admit(Some(0), 10));
        assert!(!admit(None, 10));
        assert!(access_is_private(10, 10, 0o700));
        assert!(access_is_private(10, 10, 0o600));
        assert!(!access_is_private(0, 10, 0o600));
        assert!(!access_is_private(10, 10, 0o644));
        assert!(!access_is_private(10, 10, 0o640));
    }

    #[test]
    fn an_emfile_accept_is_retried_and_a_dead_listener_is_not() {
        assert!(accept_is_transient(&io::Error::from_raw_os_error(
            libc::EMFILE
        )));
        assert!(accept_is_transient(&io::Error::from_raw_os_error(
            libc::ENFILE
        )));
        assert!(accept_is_transient(&io::Error::from_raw_os_error(
            libc::EINTR
        )));
        assert!(accept_is_transient(&io::Error::from_raw_os_error(
            libc::EAGAIN
        )));
        assert!(accept_is_transient(&io::Error::from_raw_os_error(
            libc::ENOMEM
        )));
        assert!(accept_is_transient(&io::Error::from_raw_os_error(
            libc::ECONNABORTED
        )));
        assert!(accept_is_transient(&io::Error::new(
            io::ErrorKind::WouldBlock,
            "again"
        )));
        assert!(!accept_is_transient(&io::Error::from_raw_os_error(
            libc::EBADF
        )));
        assert!(!accept_is_transient(&io::Error::new(
            io::ErrorKind::NotFound,
            "gone"
        )));
    }

    #[tokio::test]
    async fn the_socket_dir_and_file_stay_private() {
        let dir = std::env::temp_dir().join(format!(
            "hypermesh-companion-sock-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&dir);
        prepare_dir(&dir).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let listener = bind(&dir).await.unwrap();
        let file_mode = fs::metadata(socket_file(&dir))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bind_refuses_a_live_socket_without_replacing_it() {
        let dir = std::env::temp_dir().join(format!(
            "hypermesh-companion-live-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&dir);
        prepare_dir(&dir).unwrap();
        let path = socket_file(&dir);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let err = bind(&dir).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(err.to_string().contains("visor already running"));
        assert!(unix_socket_listening(&path));
        drop(listener);
        // Concurrent command tests can fork before CLOEXEC closes the inherited
        // listener. Allow that short child-startup window, but keep a hard bound.
        for _ in 0..30 {
            if !unix_socket_listening(&path) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!unix_socket_listening(&path));
        let replaced = bind(&dir).await.unwrap();
        drop(replaced);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_visor_cannot_take_the_runtime_lock() {
        let dir = std::env::temp_dir().join(format!(
            "hypermesh-visor-lock-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&dir);
        prepare_dir(&dir).unwrap();
        let first = lock_runtime(&dir).unwrap();
        let err = lock_runtime(&dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(err.to_string().contains("visor already running"));
        drop(first);
        let second = lock_runtime(&dir).unwrap();
        drop(second);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_peer_with_a_different_uid_is_rejected() {
        assert!(admit(Some(10), 10));
        assert!(!admit(Some(11), 10));
        assert!(!admit(Some(0), 10));
        assert!(!admit(None, 10));
    }

    #[test]
    fn bearer_compare_rejects_a_missing_or_wrong_token() {
        let token = "a".repeat(64);
        assert!(bearer_matches(&token, Some(&format!("Bearer {token}"))));
        assert!(bearer_matches(&token, Some(&format!("bearer {token}"))));
        assert!(!bearer_matches(&token, None));
        assert!(!bearer_matches(&token, Some("")));
        assert!(!bearer_matches(&token, Some("Basic abc")));
        assert!(!bearer_matches(&token, Some("Bearer wrong")));
        assert!(!bearer_matches(&token, Some(&format!("Bearer {token}x"))));
        assert!(!bearer_matches("", Some("Bearer ")));
        let mut flipped = token.clone();
        flipped.replace_range(63..64, "b");
        assert!(!bearer_matches(&token, Some(&format!("Bearer {flipped}"))));
    }

    #[test]
    fn the_api_token_file_is_private_and_one_line() {
        let dir = std::env::temp_dir().join(format!(
            "hypermesh-api-token-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&dir);
        prepare_dir(&dir).unwrap();
        let token = write_api_token(&dir).unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(read_api_token(&dir).unwrap(), token);
        let mode = fs::metadata(api_token_file(&dir))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let again = write_api_token(&dir).unwrap();
        assert_ne!(again, token);
        remove_api_token(&dir).unwrap();
        assert!(read_api_token(&dir).is_err());
        remove_api_token(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
