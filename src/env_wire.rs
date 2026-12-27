//! One-shot transfer to a pane launched by the Zellij server. Only the socket path
//! is visible in the pane command. Environment values never need a temporary file.

use anyhow::{Context, Result, ensure};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::{geteuid, mkdtemp};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SIZE: usize = 16 * 1024 * 1024;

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

// Socket timeouts reset on each partial read/write. Use one deadline across
// the frame, including retries after interrupted system calls.
fn retry_until<T>(
    socket: &impl AsFd,
    event: PollFlags,
    deadline: Instant,
    mut operation: impl FnMut() -> io::Result<T>,
) -> Result<T> {
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("environment socket timed out")?;
        match operation() {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            result => return Ok(result?),
        }
        let mut fds = [PollFd::new(socket.as_fd(), event)];
        // poll rounds down to milliseconds. Don't spin for the final fraction.
        let timeout = PollTimeout::try_from(remaining.as_millis().max(1))?;
        match poll(&mut fds, timeout) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

pub fn send<T>(
    vars: impl Iterator<Item = (OsString, OsString)>,
    launch: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    // Check the receiver's size limit before launching a pane. Unix environ
    // entries are KEY=VALUE followed by NUL, prefixed here by a frame length.
    let mut data = Vec::new();
    for (key, value) in vars {
        ensure!(
            data.len() + key.len() + value.len() + 2 <= MAX_SIZE,
            "oversized launch environment"
        );
        data.extend_from_slice(key.as_bytes());
        data.push(b'=');
        data.extend_from_slice(value.as_bytes());
        data.push(0);
    }
    send_frame(&data, launch, TIMEOUT)
}

fn send_frame<T>(
    data: &[u8],
    launch: impl FnOnce(&str) -> Result<T>,
    timeout: Duration,
) -> Result<T> {
    // mkdtemp creates the directory with mode 0700. Keep the path short for macOS.
    let dir = SocketDir(mkdtemp("/tmp/zag-env-XXXXXX")?);
    let path = dir.0.join("s");
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    // Zellij returns the tab/pane id without waiting for the command to exit.
    let result = launch(path.to_str().unwrap())?;
    let deadline = Instant::now() + timeout;
    let (stream, _) = retry_until(&listener, PollFlags::POLLIN, deadline, || listener.accept())
        .context("waiting for the new zag pane")?;
    drop(listener);
    drop(dir);
    check_peer(&stream)?;
    stream.set_nonblocking(true)?;
    let size = u32::try_from(data.len())?.to_le_bytes();
    for mut bytes in [size.as_slice(), data] {
        while !bytes.is_empty() {
            let n = retry_until(&stream, PollFlags::POLLOUT, deadline, || {
                (&stream).write(bytes)
            })?;
            ensure!(n > 0, "could not write launch environment");
            bytes = &bytes[n..];
        }
    }
    Ok(result)
}

pub fn receive(path: &str) -> Result<Vec<(OsString, OsString)>> {
    let stream = UnixStream::connect(path)?;
    check_peer(&stream)?;
    read_environment(stream, Instant::now() + TIMEOUT)
}

fn read_environment(stream: UnixStream, deadline: Instant) -> Result<Vec<(OsString, OsString)>> {
    stream.set_nonblocking(true)?;
    let read_exact = |mut bytes: &mut [u8]| -> Result<()> {
        while !bytes.is_empty() {
            let n = retry_until(&stream, PollFlags::POLLIN, deadline, || {
                (&stream).read(bytes)
            })?;
            ensure!(n > 0, "truncated launch environment");
            bytes = &mut bytes[n..];
        }
        Ok(())
    };
    let mut size = [0; 4];
    read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    ensure!(size <= MAX_SIZE, "oversized launch environment");
    let mut data = vec![0; size];
    read_exact(&mut data)?;
    let mut vars = Vec::new();
    for entry in data.split_inclusive(|&b| b == 0) {
        let entry = entry
            .strip_suffix(&[0])
            .context("unterminated environment entry")?;
        let eq = entry
            .iter()
            .position(|&b| b == b'=')
            .filter(|&pos| pos > 0)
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

    #[test]
    fn missing_pane_times_out_and_cleans_up() {
        let mut path = String::new();
        let result = send_frame(
            &[],
            |socket| {
                path = socket.to_owned();
                Ok(())
            },
            Duration::from_millis(20),
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("timed out"));
        assert!(!Path::new(&path).parent().unwrap().exists());
    }

    #[test]
    fn malformed_environment_is_not_applied() {
        for data in [b"A=1\0B=2".as_slice(), b"A=1\0\0", b"=bad\0"] {
            let (mut sender, reader) = UnixStream::pair().unwrap();
            sender
                .write_all(&(data.len() as u32).to_le_bytes())
                .unwrap();
            sender.write_all(data).unwrap();
            drop(sender);
            assert!(read_environment(reader, Instant::now() + TIMEOUT).is_err());
        }
    }

    #[test]
    fn partial_reads_do_not_extend_the_deadline() {
        let (mut sender, reader) = UnixStream::pair().unwrap();
        sender.write_all(&8u32.to_le_bytes()).unwrap();
        sender.write_all(b"A=1\0").unwrap();
        let deadline = Instant::now() + Duration::from_millis(20);
        let writer = std::thread::spawn(move || {
            for byte in b"B=2\0" {
                std::thread::sleep(Duration::from_millis(8));
                if sender.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        let error = read_environment(reader, deadline).unwrap_err();
        writer.join().unwrap();
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn oversized_environment_fails_before_launch() {
        let vars = [("LARGE".into(), "x".repeat(MAX_SIZE).into())];
        let result: Result<()> = send(vars.into_iter(), |_| panic!("launched a pane"));
        assert_eq!(
            result.unwrap_err().to_string(),
            "oversized launch environment"
        );
    }
}
