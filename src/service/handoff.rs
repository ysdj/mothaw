//! LaunchServices does not inherit arbitrary descriptors. During a local
//! update dev-loop holds the listening socket while the old app exits.
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::{SocketAddr, TcpListener},
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    time::Duration,
};

pub(crate) const SOCKET_ENV: &str = "YOUNG_ROUTER_DEV_LISTENER_SOCKET";

pub(super) fn offer(path: &Path, listener: &impl AsFd) -> io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    send_listener(&stream, listener)?;
    // On Darwin a pending SCM_RIGHTS message alone does not protect queued
    // TCP connections. dev-loop closes its end only after receiving the fd.
    stream.read(&mut [0])?;
    Ok(())
}

pub(super) fn send_listener(stream: &UnixStream, listener: &impl AsFd) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds = [listener.as_fd()];
    control.push(SendAncillaryMessage::ScmRights(&fds));
    sendmsg(
        stream,
        &[IoSlice::new(b"L")],
        &mut control,
        SendFlags::empty(),
    )?;
    Ok(())
}

pub(crate) fn receive(path: &Path, expected: SocketAddr) -> io::Result<TcpListener> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let listener = read_listener(&stream, expected)?;
    stream.write_all(b"L")?;
    Ok(listener)
}

pub(super) fn read_listener(stream: &UnixStream, expected: SocketAddr) -> io::Result<TcpListener> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    recvmsg(
        stream,
        &mut [IoSliceMut::new(&mut [0])],
        &mut control,
        RecvFlags::empty(),
    )?;
    let fd = control
        .drain()
        .find_map(|msg| match msg {
            RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
            _ => None,
        })
        .ok_or_else(|| io::Error::other("dev-loop did not pass the gateway listener"))?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    let listener = TcpListener::from(fd);
    if listener.local_addr()? != expected {
        return Err(io::Error::other("unexpected address on dev-loop listener"));
    }
    Ok(listener)
}
