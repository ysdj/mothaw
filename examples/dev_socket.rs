//! Unix operations used by scripts/dev-loop.sh.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
#[path = "../src/service/handoff.rs"]
mod handoff;

#[cfg(target_os = "macos")]
fn relay(path: &str, port: u16, pid: libc::pid_t) -> anyhow::Result<()> {
    use std::{
        io::{ErrorKind, Read},
        os::unix::net::UnixListener,
        time::Duration,
    };
    let channel = UnixListener::bind(path)?;
    channel.set_nonblocking(true)?;
    println!("ready");
    let socket = loop {
        // An older desktop may exit without offering its listener.
        let exited = unsafe { libc::kill(pid, 0) } != 0;
        match channel.accept() {
            Ok((sender, _)) => {
                sender.set_nonblocking(false)?;
                sender.set_read_timeout(Some(Duration::from_secs(5)))?;
                break handoff::read_listener(&sender, ([127, 0, 0, 1], port).into())?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if exited {
                    println!("closed");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(e.into()),
        }
    };
    println!("held");
    channel.set_nonblocking(false)?;
    let (mut receiver, _) = channel.accept()?;
    receiver.set_read_timeout(Some(Duration::from_secs(5)))?;
    handoff::send_listener(&receiver, &socket)?;
    let mut ack = [0];
    receiver.read_exact(&mut ack)?;
    anyhow::ensure!(ack == *b"L", "desktop did not accept the listener");
    Ok(())
}

#[cfg(target_os = "macos")]
fn swap(a: &str, b: &str) -> anyhow::Result<()> {
    use std::ffi::CString;
    let (a, b) = (CString::new(a)?, CString::new(b)?);
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use std::{
        env,
        net::TcpListener,
        os::{fd::AsRawFd, unix::process::CommandExt},
        process::Command,
    };
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        #[cfg(target_os = "macos")]
        [op, path, port, pid] if op == "relay" => relay(path, port.parse()?, pid.parse()?),
        #[cfg(target_os = "macos")]
        [op, a, b] if op == "swap" => swap(a, b),
        [op, port, exe, rest @ ..] if op == "listen" => {
            let socket = TcpListener::bind(("127.0.0.1", port.parse()?))?;
            // Pass fd 3 across exec, including when bind already returned fd 3.
            unsafe {
                if libc::setsid() < 0
                    || libc::dup2(socket.as_raw_fd(), 3) < 0
                    || libc::fcntl(3, libc::F_SETFD, 0) < 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            Err(Command::new(exe)
                .args(rest)
                .env("LISTEN_PID", std::process::id().to_string())
                .env("LISTEN_FDS", "1")
                .exec()
                .into())
        }
        _ => anyhow::bail!("expected listen, relay or swap"),
    }
}
#[cfg(not(unix))]
fn main() {
    panic!("dev-loop requires Unix");
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{Read, Write},
        net::{TcpListener, TcpStream},
    };
    #[test]
    fn queued_connection_survives_handoff() -> anyhow::Result<()> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("listener.sock");
        let original = TcpListener::bind("127.0.0.1:0")?;
        let addr = original.local_addr()?;
        let socket = path.clone();
        let worker = std::thread::spawn(move || {
            relay(
                socket.to_str().unwrap(),
                addr.port(),
                std::process::id() as i32,
            )
        });
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        handoff::offer(&path, &original)?;
        drop(original);
        let mut client = TcpStream::connect(addr)?;
        client.write_all(b"queued")?;
        let new = handoff::receive(&path, addr)?;
        worker.join().unwrap()?;
        let mut data = [0; 6];
        new.accept()?.0.read_exact(&mut data)?;
        assert_eq!(&data, b"queued");
        Ok(())
    }
    #[test]
    fn atomic_rollback() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("running");
        let b = dir.path().join("staged");
        fs::create_dir(&a)?;
        fs::create_dir(&b)?;
        fs::write(a.join("original"), b"old")?;
        for path in [&b, &a] {
            swap(a.to_str().unwrap(), b.to_str().unwrap())?;
            assert_eq!(fs::read(path.join("original"))?, b"old");
        }
        Ok(())
    }
}
