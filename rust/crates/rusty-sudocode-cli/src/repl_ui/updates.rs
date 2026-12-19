//! What the REPL loop sleeps on between passes.
//!
//! A pass runs when something arrives or when a deadline the previous pass
//! named is due. A prompt with nothing arriving and nothing scheduled runs no
//! timer, so an idle session costs no CPU here.

use std::time::Instant;

use smol::stream::StreamExt;

use super::OutputMsg;
use crate::render::wake::WakeListener;
use crate::stderr_capture::StderrArrival;

pub(super) struct Updates {
    output: smol::channel::Receiver<OutputMsg>,
    wake: WakeListener,
    /// One wait lives across passes: starting a wait registers the pipe with
    /// the reactor, which is a system call.
    stderr: smol::stream::Boxed<()>,
    /// Re-armed only when the deadline moves, for the same reason.
    timer: smol::Timer,
    armed: Option<Instant>,
}

impl Updates {
    pub(super) fn new(
        output: smol::channel::Receiver<OutputMsg>,
        wake: WakeListener,
        stderr: Option<StderrArrival>,
    ) -> Self {
        let stderr = match stderr {
            Some(arrival) => smol::stream::unfold(arrival, |arrival| async move {
                arrival.wait().await;
                Some(((), arrival))
            })
            .boxed(),
            None => smol::stream::pending().boxed(),
        };
        Self {
            output,
            wake,
            stderr,
            timer: smol::Timer::never(),
            armed: None,
        }
    }

    /// Sleep until output, a notification or captured stderr arrives, or until
    /// `deadline`. Returns the output message, if one ended the sleep.
    ///
    /// The caller reads every source on each pass and compares its deadlines
    /// with the clock, so which source ended the sleep carries no meaning.
    pub(super) async fn wait(&mut self, deadline: Option<Instant>) -> Option<OutputMsg> {
        if deadline != self.armed {
            match deadline {
                Some(at) => self.timer.set_at(at),
                None => self.timer = smol::Timer::never(),
            }
            self.armed = deadline;
        }
        let Self {
            output,
            wake,
            stderr,
            timer,
            armed,
        } = self;
        let output = async {
            match output.recv().await {
                Ok(message) => Some(message),
                // Every sender is gone at shutdown. The other sources remain.
                Err(_) => std::future::pending().await,
            }
        };
        let notified = async {
            wake.notified().await;
            None
        };
        let stderr = async {
            stderr.next().await;
            None
        };
        let due = async {
            timer.await;
            // A fired timer is spent; the next deadline arms it again.
            *armed = None;
            None
        };
        smol::future::or(
            smol::future::or(output, notified),
            smol::future::or(stderr, due),
        )
        .await
    }
}
