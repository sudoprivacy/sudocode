//! Wake-up for a renderer loop that sleeps while nothing it shows changes.
//!
//! A channel wakes its reader by itself. State shared through a lock does
//! not: its writer calls [`Wake::notify`] after the write, so the loop needs
//! no timer to find the change.

/// Notifies the loop. Notifications coalesce: any number sent before the loop
/// runs cause one pass, and one sent during a pass causes the next.
#[derive(Clone)]
pub(crate) struct Wake(smol::channel::Sender<()>);

/// The loop's end of a [`Wake`].
#[derive(Clone)]
pub(crate) struct WakeListener(smol::channel::Receiver<()>);

pub(crate) fn channel() -> (Wake, WakeListener) {
    let (tx, rx) = smol::channel::bounded(1);
    (Wake(tx), WakeListener(rx))
}

impl Wake {
    #[inline]
    pub(crate) fn notify(&self) {
        // A full slot already holds the wake-up this one would add.
        let _ = self.0.try_send(());
    }
}

impl WakeListener {
    /// Resolves once per batch of notifications. Take it before reading the
    /// shared state, so a write during the read causes another pass.
    pub(crate) async fn notified(&self) {
        if self.0.recv().await.is_err() {
            // Every notifier is gone; nothing can change through this path.
            std::future::pending::<()>().await;
        }
    }
}
