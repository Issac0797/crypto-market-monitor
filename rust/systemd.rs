//! Optional systemd progress messages. No process control or service management.
pub fn notify(message: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixDatagram;
        let Some(address) = std::env::var_os("NOTIFY_SOCKET") else {
            return Ok(());
        };
        let socket = UnixDatagram::unbound()?;
        socket.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::net::SocketAddr;
            if let Some(name) = address.as_bytes().strip_prefix(b"@") {
                socket.send_to_addr(message.as_bytes(), &SocketAddr::from_abstract_name(name)?)?;
                return Ok(());
            }
        }
        socket.send_to(message.as_bytes(), std::path::Path::new(&address))?;
    }
    #[cfg(not(unix))]
    let _ = message;
    Ok(())
}

pub async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result=tokio::signal::ctrl_c()=>result, _=terminate.recv()=>Ok(()) }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
