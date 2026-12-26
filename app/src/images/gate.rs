//! How covers are asked for over the network: a few at a time from each server, those asked for last first.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Covers asked of one server at the same time. Hundreds at once use up the handles this process may have
/// open (then nothing can be saved, either), and Navidrome refuses most of them.
const AT_ONCE: usize = 8;
/// How long a busy server is left alone at most, whatever it asks for.
const LONGEST_REST: Duration = Duration::from_secs(60);

/// When a cover was last asked for; the highest goes first. Shared with the request while it waits, so a
/// cover that comes back on the screen overtakes the others.
pub type Turn = Arc<AtomicU64>;

/// The gate to one server.
#[derive(Default)]
pub struct Gate(Mutex<State>);

#[derive(Default)]
struct State {
    busy: usize,
    waiting: Vec<(Turn, oneshot::Sender<()>)>,
    /// The server refused: nothing is asked before this.
    rest: Option<Instant>,
    /// Refusals in a row.
    refused: u32,
}

/// The gate to the server of `url`.
pub fn gate(url: &str) -> Arc<Gate> {
    static GATES: LazyLock<Mutex<HashMap<String, Arc<Gate>>>> = LazyLock::new(Mutex::default);
    let server = url::Url::parse(url).map(|u| u[..url::Position::BeforePath].to_string()).unwrap_or_default();
    GATES.lock().unwrap_or_else(PoisonError::into_inner).entry(server).or_default().clone()
}

impl Gate {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until one more cover may be asked for.
    pub async fn enter(self: &Arc<Self>, turn: &Turn) -> Pass {
        let wait = {
            let mut state = self.state();
            if state.busy < AT_ONCE {
                state.busy += 1;
                None
            } else {
                let (go, wait) = oneshot::channel();
                state.waiting.push((turn.clone(), go));
                Some(wait)
            }
        };
        if let Some(wait) = wait {
            let _ = wait.await;
        }
        let pass = Pass(self.clone());
        loop {
            let rest = self.state().rest.and_then(|until| until.checked_duration_since(Instant::now()));
            match rest {
                Some(rest) if !rest.is_zero() => tokio::time::sleep(rest).await,
                _ => return pass,
            }
        }
    }

    /// The server is too busy: it is left alone for as long as it says, else longer with every refusal.
    pub fn refused(&self, retry_after: Option<Duration>) {
        let mut state = self.state();
        let now = Instant::now();
        // The others that were on their way get the same answer.
        if state.rest.is_none_or(|until| until <= now) {
            let wait = retry_after.unwrap_or(Duration::from_secs(1 << state.refused.min(6)));
            state.refused += 1;
            state.rest = Some(now + wait.min(LONGEST_REST));
        }
    }

    pub fn answered(&self) {
        self.state().refused = 0;
    }
}

/// One request on its way.
pub struct Pass(Arc<Gate>);

impl Drop for Pass {
    fn drop(&mut self) {
        let mut state = self.0.state();
        loop {
            // The latest turn; within one (the rows of a page) in the order they were asked for.
            let next =
                (0..state.waiting.len()).rev().max_by_key(|&i| state.waiting[i].0.load(Ordering::Relaxed));
            match next {
                Some(i) => {
                    if state.waiting.remove(i).1.send(()).is_ok() {
                        return;
                    }
                }
                None => {
                    state.busy -= 1;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(n: u64) -> Turn {
        Arc::new(AtomicU64::new(n))
    }

    /// Scrolling through a long list leaves the covers of all its rows waiting; those on the screen now are
    /// not the last.
    #[tokio::test]
    async fn what_was_asked_for_last_comes_first() {
        let gate = Arc::new(Gate::default());
        let mut passes = Vec::new();
        for _ in 0..AT_ONCE {
            passes.push(gate.enter(&turn(0)).await);
        }
        let back_on_screen = turn(1);
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for (name, turn) in [("a", back_on_screen.clone()), ("b1", turn(2)), ("b2", turn(2)), ("c", turn(3))]
        {
            let (gate, order) = (gate.clone(), order.clone());
            waiting.push(tokio::spawn(async move {
                let _pass = gate.enter(&turn).await;
                order.lock().unwrap().push(name);
            }));
            tokio::task::yield_now().await;
        }
        back_on_screen.store(4, Ordering::Relaxed);
        passes.truncate(1); // as many as wait go in, in turn
        for w in waiting {
            w.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["a", "c", "b1", "b2"]);
        drop(passes);
        assert_eq!(gate.state().busy, 0);
    }

    #[tokio::test]
    async fn a_server_that_goes_on_refusing_is_asked_less_and_less() {
        let gate = Arc::new(Gate::default());
        let rests = || gate.state().rest.unwrap().saturating_duration_since(Instant::now()).as_secs_f32();
        for (refusal, want) in [1.0, 2.0, 4.0].into_iter().enumerate() {
            gate.refused(None);
            gate.refused(None);
            assert!((want - 0.5..=want).contains(&rests()), "refusal {refusal}: {}", rests());
            gate.state().rest = Some(Instant::now());
        }
        gate.answered();
        gate.refused(Some(Duration::from_secs(9999)));
        assert!((59.0..=60.0).contains(&rests()));
    }
}
