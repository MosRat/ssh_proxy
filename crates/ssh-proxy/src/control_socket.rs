pub use ssh_proxy_control::*;

pub(crate) async fn wait_for_shutdown(
    flag: &std::sync::atomic::AtomicBool,
    signal: &tokio::sync::Notify,
) {
    // notify_waiters records broadcasts for futures created before the broadcast.
    let notified = signal.notified();
    if !flag.load(std::sync::atomic::Ordering::Acquire) {
        notified.await;
    }
}

pub(crate) async fn write_control_response(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    response: &str,
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    tokio::time::timeout(CONTROL_IO_TIMEOUT, async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    })
    .await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::sync::Notify;

    #[tokio::test]
    async fn broadcast_between_creation_and_first_poll_wakes_every_waiter() {
        let notify = Notify::new();
        let first = notify.notified();
        let second = notify.notified();
        notify.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(first, second);
        })
        .await
        .unwrap();
    }
}
