//! How another thread reaches a renderer loop that sleeps while nothing it
//! shows changes.
//!
//! The loop runs no timer to look for changes. A write it is not told about
//! stays off the screen until something else wakes it. Each type here makes
//! the write and the wake-up one operation, so no caller has to pair them:
//!
//! * [`Watched`] holds state the loop reads. Changing it wakes the loop.
//! * [`WakingSender`] queues messages the loop drains. Sending wakes it.
//! * [`Sampled`] holds state that only the animated status row shows. It
//!   needs no wake-up, and a frame can read it only while that row animates.
//!
//! [`shared_with_loop!`] declares a struct that other threads hold. A field
//! of any other kind does not compile.

use std::sync::{
    mpsc::{self, Receiver, SyncSender},
    Arc, Mutex,
};

use engine_events::EngineState;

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
    /// For a frame on the loop's own thread, which can move a deadline the
    /// loop sleeps on. Another thread never calls this: it writes through
    /// [`Watched`] or [`WakingSender`].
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

/// State that another thread writes and the loop reads.
pub(crate) struct Watched<T> {
    value: Arc<Mutex<T>>,
    wake: Wake,
}

impl<T> Clone for Watched<T> {
    fn clone(&self) -> Self {
        Self {
            value: Arc::clone(&self.value),
            wake: self.wake.clone(),
        }
    }
}

impl<T: Copy + PartialEq> Watched<T> {
    pub(crate) fn new(value: T, wake: &Wake) -> Self {
        Self {
            value: Arc::new(Mutex::new(value)),
            wake: wake.clone(),
        }
    }

    #[inline]
    pub(crate) fn get(&self) -> T {
        *self.value.lock().unwrap()
    }

    /// Stores `next(current)`. A value that differs wakes the loop.
    #[inline]
    pub(crate) fn update(&self, next: impl FnOnce(T) -> T) {
        let mut value = self.value.lock().unwrap();
        let next = next(*value);
        if *value != next {
            *value = next;
            drop(value);
            self.wake.notify();
        }
    }
}

/// The sending end of a queue that the loop drains on each pass.
pub(crate) struct WakingSender<T> {
    tx: SyncSender<T>,
    wake: Wake,
}

impl<T> Clone for WakingSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            wake: self.wake.clone(),
        }
    }
}

impl<T> WakingSender<T> {
    /// Queues `message` and wakes the loop. Waits while the queue is full.
    pub(crate) fn send(&self, message: T) {
        if self.tx.send(message).is_ok() {
            self.wake.notify();
        }
    }
}

/// A bounded queue whose sender wakes the loop.
pub(crate) fn queue<T>(wake: &Wake, capacity: usize) -> (WakingSender<T>, Receiver<T>) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    (
        WakingSender {
            tx,
            wake: wake.clone(),
        },
        rx,
    )
}

/// Proof that the loop redraws the running turn's status row on a deadline.
pub(crate) struct Animating(());

impl Animating {
    /// The loop arms its animation deadline on this same condition, so a
    /// frame holds the proof only while that deadline shows it again.
    #[inline]
    pub(crate) fn when(state: EngineState) -> Option<Self> {
        (state == EngineState::Running).then_some(Self(()))
    }
}

/// State that another thread writes and only the animated status row shows.
///
/// A write wakes nothing. The next animation frame reads it.
pub(crate) struct Sampled<T>(Arc<T>);

impl<T> Clone for Sampled<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Sampled<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Arc::new(value))
    }

    /// For the thread that writes the state.
    #[inline]
    pub(crate) fn writer(&self) -> &Arc<T> {
        &self.0
    }

    /// For the frame that shows the state.
    #[inline]
    pub(crate) fn read(&self, _: &Animating) -> &T {
        &self.0
    }
}

impl<T> Sampled<Mutex<T>> {
    pub(crate) fn set(&self, value: T) {
        *self.0.lock().unwrap() = value;
    }
}

/// A type that another thread can hold without leaving the sleeping loop a
/// write it cannot see.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can change what the REPL shows without waking its loop",
    label = "another thread holds this, and the loop sleeps while idle",
    note = "use `Watched<T>` for state the loop reads, `WakingSender<T>` for messages it drains, or `Sampled<T>` for state that only the animated status row shows (render/wake.rs)"
)]
pub(crate) trait SharedWithLoop {}

impl<T> SharedWithLoop for Watched<T> {}
impl<T> SharedWithLoop for WakingSender<T> {}
impl<T> SharedWithLoop for Sampled<T> {}
// These take from the loop's thread and give it nothing.
impl<T> SharedWithLoop for Receiver<T> {}
impl<T> SharedWithLoop for std::thread::JoinHandle<T> {}
impl<T: SharedWithLoop> SharedWithLoop for Option<T> {}

/// Declares a struct that threads other than the loop's hold, and checks that
/// every field is [`SharedWithLoop`].
macro_rules! shared_with_loop {
    (
        $(#[$attr:meta])*
        $vis:vis struct $name:ident {
            $($(#[$field_attr:meta])* $field_vis:vis $field:ident: $ty:ty),* $(,)?
        }
    ) => {
        $(#[$attr])*
        $vis struct $name {
            $($(#[$field_attr])* $field_vis $field: $ty),*
        }

        impl $crate::render::wake::SharedWithLoop for $name {}

        const _: () = {
            const fn shared<T: $crate::render::wake::SharedWithLoop>(_: ::core::marker::PhantomData<T>) {}
            $(shared::<$ty>(::core::marker::PhantomData);)*
        };
    };
}
pub(crate) use shared_with_loop;
