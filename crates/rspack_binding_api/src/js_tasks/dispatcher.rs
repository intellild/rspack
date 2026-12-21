use std::sync::{
  Arc, LazyLock, Mutex,
  atomic::{AtomicUsize, Ordering, fence},
};

use crossbeam_queue::SegQueue;
use napi::Env;
use rustc_hash::FxHashMap;
use tokio::sync::Notify;

use super::JsTask;

/// Node `worker_threads` thread id used to route JS tasks to their owner.
pub(crate) type WorkerThreadId = u32;

// Bit layout for `JsTaskDispatcher::state`:
// - MSB: dispatcher closed
// - second MSB: at least one worker has registered
// - remaining bits: active worker count
const CLOSED_BIT: usize = 1 << (usize::BITS - 1);
const HAD_WORKER_BIT: usize = 1 << (usize::BITS - 2);
const ACTIVE_WORKERS_MASK: usize = !(CLOSED_BIT | HAD_WORKER_BIT);

static DISPATCHERS_BY_OWNER: LazyLock<Mutex<FxHashMap<WorkerThreadId, Arc<JsTaskDispatcher>>>> =
  LazyLock::new(Default::default);

pub(crate) fn dispatcher_for_owner(owner: WorkerThreadId) -> Option<Arc<JsTaskDispatcher>> {
  DISPATCHERS_BY_OWNER
    .lock()
    .expect("owner dispatchers lock poisoned")
    .get(&owner)
    .cloned()
}

fn remove_and_close_owner_dispatcher(owner: WorkerThreadId) {
  let removed = DISPATCHERS_BY_OWNER
    .lock()
    .expect("owner dispatchers lock poisoned")
    .remove(&owner);
  if let Some(dispatcher) = removed {
    dispatcher.close();
  }
}

pub(crate) fn close_owner_dispatcher(owner: WorkerThreadId) {
  if let Some(dispatcher) = dispatcher_for_owner(owner) {
    dispatcher.close();
  }
}

pub(crate) fn ensure_owner_dispatcher(env: &Env, owner: WorkerThreadId) -> napi::Result<()> {
  if cfg!(target_family = "wasm") {
    return Ok(());
  }
  let existing = {
    let mut dispatchers = DISPATCHERS_BY_OWNER
      .lock()
      .expect("owner dispatchers lock poisoned");
    match dispatchers.entry(owner) {
      std::collections::hash_map::Entry::Vacant(entry) => {
        entry.insert(Arc::new(JsTaskDispatcher::new()));
        None
      }
      std::collections::hash_map::Entry::Occupied(entry) => Some(Arc::clone(entry.get())),
    }
  };
  if let Some(dispatcher) = existing {
    if dispatcher.is_closed() {
      return Err(napi::Error::from_reason("JS task pool is closed"));
    }
    return Ok(());
  }
  if let Err(error) = env.add_env_cleanup_hook((), move |_| {
    remove_and_close_owner_dispatcher(owner);
  }) {
    remove_and_close_owner_dispatcher(owner);
    return Err(error);
  }
  Ok(())
}

pub struct JsTaskDispatcher {
  queue: SegQueue<JsTask>,
  notify: Notify,
  state: AtomicUsize,
}

impl JsTaskDispatcher {
  fn new() -> Self {
    Self {
      queue: SegQueue::new(),
      notify: Notify::new(),
      state: AtomicUsize::new(0),
    }
  }

  pub fn is_closed(&self) -> bool {
    (self.state.load(Ordering::Acquire) & CLOSED_BIT) != 0
  }

  pub fn has_pending_tasks(&self) -> bool {
    !self.queue.is_empty()
  }

  pub fn notify(&self) -> &Notify {
    &self.notify
  }

  pub fn notify_one_worker(&self) {
    if !self.queue.is_empty() && !self.is_closed() {
      self.notify.notify_one();
    }
  }

  pub fn register_worker(&self) -> bool {
    let mut current = self.state.load(Ordering::Acquire);
    loop {
      if (current & CLOSED_BIT) != 0 {
        return false;
      }
      let active = current & ACTIVE_WORKERS_MASK;
      debug_assert!(active < ACTIVE_WORKERS_MASK);
      let next = (current & !ACTIVE_WORKERS_MASK) | HAD_WORKER_BIT | (active + 1);
      match self
        .state
        .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
      {
        Ok(_) => return true,
        Err(observed) => current = observed,
      }
    }
  }

  pub fn unregister_worker(&self) {
    let mut current = self.state.load(Ordering::Acquire);
    loop {
      let active = current & ACTIVE_WORKERS_MASK;
      if active == 0 {
        return;
      }
      let next = (current & !ACTIVE_WORKERS_MASK) | (active - 1);
      match self
        .state
        .compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::Acquire)
      {
        Ok(_) => {
          if active == 1 {
            // Pair with the SeqCst fence after queue.push() in dispatch_worker()
            // so a task pushed concurrently with the last worker exiting is never stranded.
            fence(Ordering::SeqCst);
            self.fail_queued_tasks("No JS task workers are available");
            self.notify.notify_waiters();
          }
          return;
        }
        Err(observed) => current = observed,
      }
    }
  }

  pub fn dispatch_worker(&self, task: JsTask) {
    let state = self.state.load(Ordering::Acquire);
    if (state & CLOSED_BIT) != 0 {
      task.fail("JS task queue is closed");
      return;
    }
    if (state & HAD_WORKER_BIT) != 0 && (state & ACTIVE_WORKERS_MASK) == 0 {
      task.fail("No JS task workers are available");
      return;
    }
    self.queue.push(task);

    // Order the push before observing closed / active_workers so concurrent
    // close() or final unregister_worker() cannot leave a task stranded.
    fence(Ordering::SeqCst);
    let post_state = self.state.load(Ordering::Acquire);
    if (post_state & CLOSED_BIT) != 0 {
      self.fail_queued_tasks("JS task queue is closed");
      return;
    }
    if (post_state & HAD_WORKER_BIT) != 0 && (post_state & ACTIVE_WORKERS_MASK) == 0 {
      self.fail_queued_tasks("No JS task workers are available");
      return;
    }

    // Fast path is lock-free when no worker is parked on the cold path.
    self.notify.notify_one();
  }

  pub fn try_pop(&self) -> Option<JsTask> {
    if self.is_closed() {
      return None;
    }
    let task = self.queue.pop()?;
    if self.is_closed() {
      task.fail("JS task queue is closed");
      return None;
    }
    Some(task)
  }

  pub fn close(&self) {
    self.state.fetch_or(CLOSED_BIT, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    self.fail_queued_tasks("JS task queue is closed");
    self.notify.notify_waiters();
  }

  fn fail_queued_tasks(&self, reason: &str) {
    while let Some(task) = self.queue.pop() {
      task.fail(reason);
    }
  }
}
