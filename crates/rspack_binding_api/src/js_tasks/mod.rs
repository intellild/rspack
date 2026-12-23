mod dispatcher;
mod task;

use std::{
  cell::RefCell,
  future::{Future, poll_fn},
  pin::{Pin, pin},
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  task::Poll,
};

use dispatcher::JsTaskDispatcher;
pub(crate) use dispatcher::{
  close_owner_dispatcher, dispatcher_for_owner, ensure_owner_dispatcher,
};
use napi::{
  Status,
  bindgen_prelude::*,
  threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
};
use rspack_napi::NapiErrorToRspackErrorExt;
pub use task::JsTask;
use task::PendingTaskReply;
use tokio::sync::{Notify, watch};

use crate::{
  error::RspackError,
  js_helpers::{JsHelpers, register_worker_js_helpers},
};

type WakeDoorbell = Arc<ThreadsafeFunction<u32, (), u32, Status, false, true>>;

/// RAII guard for a re-entrant worker task slot opened during a nested Rust
/// async call (such as `JsLoaderContext::import_module`).
pub(crate) struct ReentrantSlotGuard {
  allowed_slots: Arc<AtomicUsize>,
}

impl Drop for ReentrantSlotGuard {
  fn drop(&mut self) {
    self.allowed_slots.fetch_sub(1, Ordering::AcqRel);
  }
}

struct WorkerSubscription {
  dispatcher: Arc<JsTaskDispatcher>,
  arm_notify: Arc<Notify>,
  armed: Arc<AtomicBool>,
  allowed_slots: Arc<AtomicUsize>,
  wake_fn: WakeDoorbell,
  // Transitions from `false` to `true` at most once during env teardown.
  cancel_tx: Arc<watch::Sender<bool>>,
  // In-flight task replies owned exclusively by this worker JS thread.
  // Almost always contains 1 entry (or small N during recursive importModule).
  in_flight: Vec<(u32, PendingTaskReply)>,
  next_task_id: u32,
}

impl WorkerSubscription {
  fn allocate_task_id(&mut self) -> u32 {
    let id = self.next_task_id;
    self.next_task_id = id.wrapping_add(1);
    if self.next_task_id == 0 {
      self.next_task_id = 1;
    }
    id
  }

  fn insert_in_flight(&mut self, reply: PendingTaskReply) -> u32 {
    let id = self.allocate_task_id();
    self.in_flight.push((id, reply));
    id
  }

  fn take_in_flight(&mut self, id: u32) -> Option<PendingTaskReply> {
    let idx = self
      .in_flight
      .iter()
      .position(|(task_id, _)| *task_id == id)?;
    Some(self.in_flight.swap_remove(idx).1)
  }

  fn fail_in_flight(&mut self, message: &str) {
    for (_, reply) in self.in_flight.drain(..) {
      reply.fail(message);
    }
  }
}

impl Drop for WorkerSubscription {
  fn drop(&mut self) {
    self.fail_in_flight("JS task worker exited before completing task");
  }
}

fn spawn_cold_waiter(
  dispatcher: Arc<JsTaskDispatcher>,
  arm_notify: Arc<Notify>,
  armed: Arc<AtomicBool>,
  allowed_slots: Arc<AtomicUsize>,
  mut cancel_rx: watch::Receiver<bool>,
  wake_fn: WakeDoorbell,
) {
  let fut: Pin<Box<dyn Future<Output = ()> + Send + 'static>> = Box::pin(async move {
    loop {
      // Phase 1: sleep until JS runs out of queued tasks and arms the cold waiter.
      while !armed.load(Ordering::Acquire) {
        if *cancel_rx.borrow() || dispatcher.is_closed() {
          return;
        }
        let mut arm = pin!(arm_notify.notified());
        arm.as_mut().enable();
        if armed.load(Ordering::Acquire) {
          break;
        }
        let mut cancel = pin!(cancel_rx.changed());
        let cancelled = poll_fn(|cx| {
          if cancel.as_mut().poll(cx).is_ready() {
            return Poll::Ready(true);
          }
          if arm.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
          }
          Poll::Pending
        })
        .await;
        if cancelled {
          return;
        }
      }

      if *cancel_rx.borrow() || dispatcher.is_closed() {
        return;
      }

      // Phase 2: worker is idle; wait on the dispatcher's Notify for new work.
      let mut should_wake = false;
      loop {
        if *cancel_rx.borrow() || dispatcher.is_closed() {
          break;
        }
        if dispatcher.has_pending_tasks() {
          should_wake = true;
          break;
        }
        let mut notified = pin!(dispatcher.notify().notified());
        // Register waiter BEFORE rechecking queue to guarantee zero lost wakeups.
        notified.as_mut().enable();
        if dispatcher.has_pending_tasks() {
          should_wake = true;
          break;
        }
        if dispatcher.is_closed() {
          break;
        }
        let mut cancel = pin!(cancel_rx.changed());
        let cancelled = poll_fn(|cx| {
          if cancel.as_mut().poll(cx).is_ready() {
            return Poll::Ready(true);
          }
          if notified.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
          }
          Poll::Pending
        })
        .await;
        if cancelled {
          break;
        }
      }

      if !should_wake || *cancel_rx.borrow() || dispatcher.is_closed() {
        // If this worker is exiting right as work arrived, forward the wake to another worker.
        dispatcher.notify_one_worker();
        return;
      }

      // Phase 3: ring the worker's weak JS doorbell once so it re-enters its sync drain loop.
      if armed.swap(false, Ordering::AcqRel) {
        let allowed = allowed_slots.load(Ordering::Acquire) as u32;
        let status = wake_fn.call(allowed, ThreadsafeFunctionCallMode::NonBlocking);
        if status != Status::Ok {
          dispatcher.notify_one_worker();
          return;
        }
      }
    }
  });
  rspack_napi::runtime::spawn(fut);
}

thread_local! {
  // Keeps the per-worker-env subscription alive until env teardown.
  static WORKER_SUBSCRIPTION: RefCell<Option<WorkerSubscription>> = const { RefCell::new(None) };
}

pub(crate) fn is_worker_subscribed() -> bool {
  WORKER_SUBSCRIPTION.with(|slot| slot.borrow().is_some())
}

/// Opens an additional re-entrant task slot on the current worker while a
/// nested Rust async call (such as `importModule`) awaits work that may enqueue
/// more JS tasks, and schedules an asynchronous wakeup on the worker loop.
pub(crate) fn acquire_reentrant_slot() -> napi::Result<ReentrantSlotGuard> {
  let (allowed_slots, wake_fn) = WORKER_SUBSCRIPTION.with(|slot| {
    let borrow = slot.borrow();
    let sub = borrow
      .as_ref()
      .ok_or_else(|| napi::Error::from_reason("Worker JS task subscription has closed"))?;
    Ok::<_, napi::Error>((Arc::clone(&sub.allowed_slots), Arc::clone(&sub.wake_fn)))
  })?;
  let allowed = allowed_slots.fetch_add(1, Ordering::AcqRel) + 1;
  let guard = ReentrantSlotGuard { allowed_slots };
  let _ = wake_fn.call(allowed as u32, ThreadsafeFunctionCallMode::NonBlocking);
  Ok(guard)
}

fn js_error_to_rspack_error(env: &Env, error: Unknown<'_>) -> rspack_error::Error {
  if let Ok(err) = unsafe { RspackError::from_napi_value(env.raw(), error.raw()) } {
    if let Some(diagnostic) = err.rust_diagnostic.as_ref() {
      return diagnostic.error.clone();
    }
    return err.into();
  }
  let message = error
    .coerce_to_string()
    .and_then(|s| s.into_utf8())
    .and_then(|s| s.into_owned())
    .unwrap_or_else(|_| "Unknown JavaScript error".to_string());
  rspack_error::error!("{message}")
}

#[napi(object, object_from_js = false)]
pub struct JsPendingTask<'env> {
  pub id: u32,
  #[napi(ts_type = "JsTask")]
  pub task: Unknown<'env>,
  pub allowed_slots: u32,
}

#[napi]
pub fn subscribe_js_tasks(
  env: Env,
  owner_thread_id: u32,
  #[napi(ts_arg_type = "(allowedSlots: number) => void")] on_wake: Function<'_, u32, ()>,
  helpers: JsHelpers<'_>,
) -> napi::Result<()> {
  // Separate WASI instances do not share the native task queue.
  if cfg!(target_family = "wasm") {
    return Err(napi::Error::from_reason(
      "JS task workers require the native Rspack binding; separate WASI instances do not share the JS task queue",
    ));
  }
  rspack_napi::runtime::ensure_runtime(&env)?;
  register_worker_js_helpers(&env, helpers)?;
  WORKER_SUBSCRIPTION.with(|slot| {
    if slot.borrow().is_some() {
      return Ok(());
    }
    let dispatcher = dispatcher_for_owner(owner_thread_id)
      .ok_or_else(|| napi::Error::from_reason("JS task worker owner is unavailable"))?;
    let wake_fn: WakeDoorbell = Arc::new(
      on_wake
        .build_threadsafe_function::<u32>()
        .callee_handled::<false>()
        .max_queue_size::<0>()
        .weak::<true>()
        .build()?,
    );
    if !dispatcher.register_worker() {
      return Err(napi::Error::from_reason("JS task queue is closed"));
    }
    let arm_notify = Arc::new(Notify::new());
    let armed = Arc::new(AtomicBool::new(false));
    let allowed_slots = Arc::new(AtomicUsize::new(1));
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_tx = Arc::new(cancel_tx);
    let sub = WorkerSubscription {
      dispatcher: Arc::clone(&dispatcher),
      arm_notify: Arc::clone(&arm_notify),
      armed: Arc::clone(&armed),
      allowed_slots: Arc::clone(&allowed_slots),
      wake_fn: Arc::clone(&wake_fn),
      cancel_tx: Arc::clone(&cancel_tx),
      in_flight: Vec::with_capacity(4),
      next_task_id: 1,
    };
    if let Err(error) = env.add_env_cleanup_hook((), |_| {
      if let Some(mut sub) = WORKER_SUBSCRIPTION.with(|slot| slot.borrow_mut().take()) {
        sub.cancel_tx.send_replace(true);
        sub.fail_in_flight("JS task worker exited before completing task");
        sub.dispatcher.unregister_worker();
      }
    }) {
      dispatcher.unregister_worker();
      return Err(error);
    }
    spawn_cold_waiter(
      dispatcher,
      arm_notify,
      armed,
      allowed_slots,
      cancel_rx,
      wake_fn,
    );
    *slot.borrow_mut() = Some(sub);
    Ok(())
  })
}

/// Hot-path single N-API crossing for worker drain loops:
/// 1) Completes `prev_id` (if provided) directly on its oneshot reply channel.
/// 2) When `pop_next` is not `false` and `active_slots <= allowed_slots`, pops
///    the next task synchronously from the lock-free MPMC queue, or arms the
///    cold-path Tokio waiter when empty.
#[napi]
pub fn complete_and_try_pop_js_task<'env>(
  env: &'env Env,
  prev_id: Option<u32>,
  #[napi(ts_arg_type = "unknown")] prev_result: Option<Unknown<'env>>,
  #[napi(ts_arg_type = "unknown")] prev_error: Option<Unknown<'env>>,
  active_slots: Option<u32>,
  pop_next: Option<bool>,
) -> napi::Result<Option<JsPendingTask<'env>>> {
  // Complete previous task without holding any WORKER_SUBSCRIPTION borrow across FromNapiValue.
  if let Some(id) = prev_id {
    let reply = WORKER_SUBSCRIPTION.with(|slot| {
      slot
        .borrow_mut()
        .as_mut()
        .and_then(|sub| sub.take_in_flight(id))
    });
    if let Some(reply) = reply {
      if let Some(error) = prev_error {
        reply.fail_error(js_error_to_rspack_error(env, error));
      } else if let Some(raw_result) = prev_result {
        reply.complete_from_napi(env, raw_result);
      } else {
        reply.fail("JS task completed without a result");
      }
    }
  }

  if pop_next == Some(false) {
    WORKER_SUBSCRIPTION.with(|slot| {
      if let Some(sub) = slot.borrow().as_ref() {
        sub.dispatcher.notify_one_worker();
      }
    });
    return Ok(None);
  }

  let active = active_slots.unwrap_or(1) as usize;
  loop {
    let next_task = WORKER_SUBSCRIPTION.with(|slot| {
      let borrow = slot.borrow();
      let sub = borrow.as_ref()?;
      let allowed = sub.allowed_slots.load(Ordering::Acquire);
      if active > allowed {
        sub.dispatcher.notify_one_worker();
        return None;
      }
      if let Some(task) = sub.dispatcher.try_pop() {
        return Some((task, allowed as u32));
      }
      if !sub.dispatcher.is_closed() {
        if !sub.armed.swap(true, Ordering::AcqRel) {
          sub.arm_notify.notify_one();
        }
        if let Some(task) = sub.dispatcher.try_pop() {
          return Some((task, sub.allowed_slots.load(Ordering::Acquire) as u32));
        }
      }
      None
    });

    let Some((task, allowed_slots)) = next_task else {
      return Ok(None);
    };

    let (task, reply) = task.into_pending();
    // Convert outside WORKER_SUBSCRIPTION borrow because ModuleObject::to_napi_value
    // checks is_worker_subscribed() and invokes worker JS helpers.
    let raw_task = match unsafe { ToNapiValue::to_napi_value(env.raw(), task) } {
      Ok(raw) => raw,
      Err(error) => {
        reply.fail_error(error.to_rspack_error(env));
        if !is_worker_subscribed() {
          return Ok(None);
        }
        continue;
      }
    };

    let mut reply = Some(reply);
    let task_id = WORKER_SUBSCRIPTION.with(|slot| {
      slot
        .borrow_mut()
        .as_mut()
        .and_then(|sub| reply.take().map(|r| sub.insert_in_flight(r)))
    });
    let Some(id) = task_id else {
      if let Some(reply) = reply {
        reply.fail("JS task subscription has closed");
      }
      return Ok(None);
    };

    return Ok(Some(JsPendingTask {
      id,
      task: unsafe { Unknown::from_raw_unchecked(env.raw(), raw_task) },
      allowed_slots,
    }));
  }
}

/// Forwards a wake signal to another idle worker when the current worker cannot
/// immediately accept a new task (for example, all re-entrant slots are busy).
#[napi]
pub fn relay_js_task_wake() {
  WORKER_SUBSCRIPTION.with(|slot| {
    if let Some(sub) = slot.borrow().as_ref() {
      sub.dispatcher.notify_one_worker();
    }
  });
}

#[napi]
pub fn ensure_js_task_pool(env: Env, owner_thread_id: u32) -> napi::Result<()> {
  ensure_owner_dispatcher(&env, owner_thread_id)
}

#[napi]
pub fn close_js_task_pool(owner_thread_id: u32) {
  if !cfg!(target_family = "wasm") {
    close_owner_dispatcher(owner_thread_id);
  }
}
