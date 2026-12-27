//! One-shot transfer to a pane launched by the Zellij server. Only the socket path
//! is visible in the pane command. Environment values never need a temporary file.

use anyhow::{Context, Result, ensure};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::{geteuid, mkdtemp};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

struct SocketDir(PathBuf);

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("s"));
        let _ = fs::remove_dir(&self.0);
    }
}

// Check both ends. In particular a saved pane command can outlive its socket.
fn check_peer(stream: &UnixStream) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let uid =
        nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?.uid();
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let uid = nix::unistd::getpeereid(stream)?.0.as_raw();
    ensure!(
        uid == geteuid().as_raw(),
        "unexpected environment socket owner"
    );
    Ok(())
}

pub fn send<T>(
    vars: impl Iterator<Item = (OsString, OsString)>,
    launch: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    // mkdtemp creates the directory with mode 0700. Keep the path short for macOS.
    let dir = SocketDir(mkdtemp("/tmp/zag-env-XXXXXX")?);
    let path = dir.0.join("s");
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    // Zellij returns the tab/pane id without waiting for the command to exit.
    let result = launch(path.to_str().unwrap())?;
    let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
    ensure!(
        poll(&mut fds, PollTimeout::try_from(TIMEOUT)?)? > 0,
        "timed out waiting for the new zag pane"
    );
    let (mut stream, _) = listener.accept()?;
    drop(listener);
    drop(dir);
    check_peer(&stream)?;
    // BSD sockets can inherit O_NONBLOCK from the listener.
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(TIMEOUT))?;

    // Unix environ entries are KEY=VALUE followed by NUL. The byte count detects
    // truncated transfers even if the last received entry happens to be complete.
    let mut data = Vec::new();
    for (key, value) in vars {
        data.extend_from_slice(key.as_bytes());
        data.push(b'=');
        data.extend_from_slice(value.as_bytes());
        data.push(0);
    }
    stream.write_all(&u32::try_from(data.len())?.to_le_bytes())?;
    stream.write_all(&data)?;
    Ok(result)
}

pub fn receive(path: &str) -> Result<Vec<(OsString, OsString)>> {
    let mut stream = UnixStream::connect(path)?;
    check_peer(&stream)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(size <= 16 * 1024 * 1024, "oversized launch environment");
    let mut data = vec![0; size];
    stream.read_exact(&mut data)?;
    let mut vars = Vec::new();
    for entry in data.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let eq = entry
            .iter()
            .position(|&b| b == b'=')
            .context("invalid environment entry")?;
        let key = OsStr::from_bytes(&entry[..eq]);
        let value = OsStr::from_bytes(&entry[eq + 1..]);
        vars.push((key.to_owned(), value.to_owned()));
    }
    Ok(vars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    #[test]
    fn roundtrip_and_cleanup() {
        let vars = vec![
            ("EMPTY".into(), OsString::new()),
            ("RAW".into(), OsStr::from_bytes(b"a=b\n\xff").to_owned()),
            ("LARGE".into(), "x".repeat(512 * 1024).into()),
        ];
        let mut path = String::new();
        let reader = send(vars.clone().into_iter(), |socket| {
            path = socket.to_owned();
            let dir = Path::new(socket).parent().unwrap();
            assert_eq!(dir.metadata()?.permissions().mode() & 0o777, 0o700);
            let socket = socket.to_owned();
            Ok(std::thread::spawn(move || receive(&socket)))
        })
        .unwrap();
        assert_eq!(reader.join().unwrap().unwrap(), vars);
        assert!(!Path::new(&path).parent().unwrap().exists());
        assert!(receive(&path).is_err());
    }

    #[test]
    fn launch_error_cleans_up_without_waiting_for_a_pane() {
        let mut path = String::new();
        let result: Result<()> = send(std::iter::empty(), |socket| {
            path = socket.to_owned();
            anyhow::bail!("launch failed")
        });
        assert_eq!(result.unwrap_err().to_string(), "launch failed");
        assert!(!Path::new(&path).parent().unwrap().exists());
    }
}
