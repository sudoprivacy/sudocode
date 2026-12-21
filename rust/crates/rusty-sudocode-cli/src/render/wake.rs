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
//! * [`ReadOnInput`] holds state the screen never shows by itself. It needs
//!   no wake-up, and only the handler of a key or a paste can read it.
//!
//! Two structs carry everything between the loop and the other threads, and
//! a field of any other kind does not compile in either:
//!
//! * [`shared_with_loop!`] declares what the other threads hold.
//! * [`held_by_loop!`] declares what the loop holds. Besides the types above
//!   it takes [`Local`] state, which the loop makes for itself, the loop's
//!   ends of its channels, and values that are fixed before it starts.

use std::sync::{
    mpsc::{self, Receiver, SyncSender},
    Arc, Mutex,
};

use engine_events::EngineState;
use iocraft::prelude::{KeyCode, TerminalEvent};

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

/// Proof that the terminal has just delivered a key or a paste.
pub(crate) struct OnInput(());

impl OnInput {
    #[inline]
    pub(crate) fn event(_: &TerminalEvent) -> Self {
        Self(())
    }

    /// For a handler that has taken the event apart.
    #[inline]
    pub(crate) fn key(_: KeyCode) -> Self {
        Self(())
    }
}

/// State that another thread writes and the screen never shows by itself:
/// the loop consults it while it handles a key or a paste.
///
/// A write wakes nothing. The handler reads the value it needs at that moment.
pub(crate) struct ReadOnInput<T: ?Sized>(Arc<T>);

impl<T: ?Sized> Clone for ReadOnInput<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: ?Sized> ReadOnInput<T> {
    pub(crate) fn new(value: Arc<T>) -> Self {
        Self(value)
    }

    /// For the handler of the input.
    #[inline]
    pub(crate) fn read(&self, _: &OnInput) -> &T {
        &self.0
    }
}

/// State that the loop makes for itself. It starts from a value that nothing
/// else holds, so no other thread can write it.
pub(crate) struct Local<T>(Arc<Mutex<T>>);

impl<T> Local<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(value)))
    }
}

impl<T> std::ops::Deref for Local<T> {
    type Target = Arc<Mutex<T>>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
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

/// A type that the loop can hold without reading a write it was not woken
/// for.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can change what the REPL shows without waking its loop",
    label = "the loop reads this, and sleeps while idle",
    note = "state that another thread writes is `Watched<T>`, `Sampled<T>` or `ReadOnInput<T>`, or it arrives as a message through a `WakingSender<T>`; state that only the loop uses is `Local<T>` (render/wake.rs)"
)]
pub(crate) trait HeldByLoop {}

impl<T> HeldByLoop for Watched<T> {}
impl<T> HeldByLoop for Sampled<T> {}
impl<T: ?Sized> HeldByLoop for ReadOnInput<T> {}
impl<T> HeldByLoop for Local<T> {}
impl<T: HeldByLoop> HeldByLoop for Option<T> {}
// The loop's own ends of its channels. It awaits the first two, and a send
// from it changes nothing it shows.
impl HeldByLoop for WakeListener {}
impl<T> HeldByLoop for smol::channel::Receiver<T> {}
impl<T> HeldByLoop for SyncSender<T> {}
// A frame notifies with this for the deadlines it moves.
impl HeldByLoop for Wake {}

/// Declares a struct and checks that every field implements a trait of this
/// module.
macro_rules! struct_with_fields {
    (
        $bound:ident;
        $(#[$attr:meta])*
        $vis:vis struct $name:ident {
            $($(#[$field_attr:meta])* $field_vis:vis $field:ident: $ty:ty),* $(,)?
        }
    ) => {
        $(#[$attr])*
        $vis struct $name {
            $($(#[$field_attr])* $field_vis $field: $ty),*
        }

        const _: () = {
            const fn checked<T: $crate::render::wake::$bound>(_: ::core::marker::PhantomData<T>) {}
            $(checked::<$ty>(::core::marker::PhantomData);)*
        };
    };
}
pub(crate) use struct_with_fields;

/// Declares a struct that threads other than the loop's hold, and checks that
/// every field is [`SharedWithLoop`].
macro_rules! shared_with_loop {
    ($(#[$attr:meta])* $vis:vis struct $name:ident $fields:tt) => {
        $crate::render::wake::struct_with_fields! {
            SharedWithLoop;
            $(#[$attr])*
            $vis struct $name $fields
        }

        impl $crate::render::wake::SharedWithLoop for $name {}
        // Every write to it wakes the loop or needs no wake-up, so the loop
        // can hold it too.
        impl $crate::render::wake::HeldByLoop for $name {}
    };
}
pub(crate) use shared_with_loop;

/// Declares the struct that the loop reads its state from, and checks that
/// every field is [`HeldByLoop`].
macro_rules! held_by_loop {
    ($(#[$attr:meta])* $vis:vis struct $name:ident $fields:tt) => {
        $crate::render::wake::struct_with_fields! {
            HeldByLoop;
            $(#[$attr])*
            $vis struct $name $fields
        }
    };
}
pub(crate) use held_by_loop;
