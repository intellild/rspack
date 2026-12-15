use std::{
  cell::OnceCell,
  ffi::{CStr, c_void},
  fmt::Debug,
  marker::PhantomData,
  ptr,
  sync::{Arc, Weak},
};

use napi::{
  Env, JsValue, Status, Unknown, ValueType,
  bindgen_prelude::{
    FromNapiValue, JsValuesTupleIntoVec, Promise, TypeName, ValidateNapiValue, check_status,
  },
  sys::{self, napi_env, napi_value},
  threadsafe_function::ThreadsafeFunctionHandle,
};
use oneshot::{Receiver, channel};
use rspack_error::{Error, Result};

use crate::{JsCallback, NapiErrorToRspackErrorExt};

const TSFN_ASYNC_RESOURCE_NAME: &CStr = c"rspack_threadsafe_function";

type ErrorResolver = dyn FnOnce(Env);
type FinalizeFn = Box<dyn FnOnce() + 'static>;
type ReturnHandler = Box<dyn FnOnce(napi::Result<Unknown<'static>>, Env)>;

thread_local! {
  // Each Node worker has its own JS thread and env. Capture its resolver when
  // constructing a TSFN; error resolution itself can run on a Rust worker.
  static ERROR_RESOLVER: OnceCell<JsCallback<Box<ErrorResolver>>> = const { OnceCell::new() };
}

struct CallData {
  args: DynJsArgs,
  on_return: ReturnHandler,
}

#[derive(Clone)]
struct ThreadsafeFunctionInner {
  handle: Arc<ThreadsafeFunctionHandle>,
  error_resolver: JsCallback<Box<ErrorResolver>>,
}

pub struct ThreadsafeFunction<T: 'static + JsValuesTupleIntoVec, R> {
  inner: ThreadsafeFunctionInner,
  _data: PhantomData<fn(T) -> R>,
}

pub struct DynThreadsafeFunction {
  inner: ThreadsafeFunctionInner,
}

struct DynJsArgs(Box<dyn DynJsArgsToVec>);

trait DynJsArgsToVec {
  fn into_vec(self: Box<Self>, env: napi_env) -> napi::Result<Vec<napi_value>>;
}

impl<T: JsValuesTupleIntoVec> DynJsArgsToVec for T {
  fn into_vec(self: Box<Self>, env: napi_env) -> napi::Result<Vec<napi_value>> {
    (*self).into_vec(env)
  }
}

impl DynJsArgs {
  fn into_vec(self, env: napi_env) -> napi::Result<Vec<napi_value>> {
    self.0.into_vec(env)
  }
}

impl<T: 'static + JsValuesTupleIntoVec, R> Debug for ThreadsafeFunction<T, R> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ThreadsafeFunction").finish_non_exhaustive()
  }
}

impl<T: 'static + JsValuesTupleIntoVec, R> Clone for ThreadsafeFunction<T, R> {
  fn clone(&self) -> Self {
    Self {
      inner: self.inner.clone(),
      _data: PhantomData,
    }
  }
}

impl Debug for DynThreadsafeFunction {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("DynThreadsafeFunction")
      .finish_non_exhaustive()
  }
}

impl Clone for DynThreadsafeFunction {
  fn clone(&self) -> Self {
    Self {
      inner: self.inner.clone(),
    }
  }
}

unsafe impl Sync for ThreadsafeFunctionInner {}
unsafe impl Send for ThreadsafeFunctionInner {}
unsafe impl<T: 'static + JsValuesTupleIntoVec, R> Sync for ThreadsafeFunction<T, R> {}
unsafe impl<T: 'static + JsValuesTupleIntoVec, R> Send for ThreadsafeFunction<T, R> {}
unsafe impl Sync for DynThreadsafeFunction {}
unsafe impl Send for DynThreadsafeFunction {}

unsafe extern "C" fn thread_finalize_cb(
  _env: sys::napi_env,
  finalize_data: *mut c_void,
  finalize_hint: *mut c_void,
) {
  let handle = unsafe { Weak::<ThreadsafeFunctionHandle>::from_raw(finalize_data.cast()) };
  if let Some(handle) = handle.upgrade() {
    handle.with_write_aborted(|mut aborted| {
      *aborted = true;
    });
  }
  if !finalize_hint.is_null() {
    let finalize = unsafe { Box::<FinalizeFn>::from_raw(finalize_hint.cast()) };
    finalize();
  }
}

fn capture_pending_exception_or(raw_env: sys::napi_env, err: napi::Error) -> napi::Error {
  let has_pending = if err.status == Status::PendingException {
    true
  } else {
    let mut is_pending = false;
    let status = unsafe { sys::napi_is_exception_pending(raw_env, &mut is_pending) };
    status == sys::Status::napi_ok && is_pending
  };
  if has_pending {
    let mut exception = ptr::null_mut();
    if unsafe { sys::napi_get_and_clear_last_exception(raw_env, &mut exception) }
      == sys::Status::napi_ok
      && !exception.is_null()
    {
      let mut captured = napi::Error::from_unknown_without_coercion(unsafe {
        Unknown::from_raw_unchecked(raw_env, exception)
      });
      captured.status = err.status;
      return captured;
    }
  }
  err
}

unsafe extern "C" fn call_js_cb(
  raw_env: sys::napi_env,
  js_callback: sys::napi_value,
  _context: *mut c_void,
  data: *mut c_void,
) {
  if data.is_null() {
    return;
  }
  // Reclaim call data before returning on shutdown drain so queued arguments
  // and reply senders are dropped when Node tears down the env with a null
  // env or callback.
  let call_data = unsafe { Box::<CallData>::from_raw(data.cast()) };
  if raw_env.is_null() || js_callback.is_null() {
    return;
  }

  let env = Env::from_raw(raw_env);
  let mut recv = ptr::null_mut();
  let status = unsafe { sys::napi_get_undefined(raw_env, &mut recv) };
  if status != sys::Status::napi_ok {
    (call_data.on_return)(Err(napi::Error::from_status(Status::from(status))), env);
    return;
  }

  let args = match call_data.args.into_vec(raw_env) {
    Ok(args) => args,
    Err(err) => {
      let err = capture_pending_exception_or(raw_env, err);
      (call_data.on_return)(Err(err), env);
      return;
    }
  };

  let mut return_value = ptr::null_mut();
  let status = unsafe {
    sys::napi_call_function(
      raw_env,
      recv,
      js_callback,
      args.len(),
      args.as_ptr(),
      &mut return_value,
    )
  };
  let result = if status == sys::Status::napi_ok {
    Ok(unsafe { Unknown::from_raw_unchecked(raw_env, return_value) })
  } else {
    Err(capture_pending_exception_or(
      raw_env,
      napi::Error::from_status(Status::from(status)),
    ))
  };
  (call_data.on_return)(result, env);
}

#[cold]
fn tsfn_call_error(status: Status) -> Error {
  rspack_error::error!("Failed to call JavaScript threadsafe function: {status:?}")
}

#[cold]
fn tsfn_closed_error() -> Error {
  rspack_error::error!("JavaScript environment closed before threadsafe function returned")
}

impl ThreadsafeFunctionInner {
  unsafe fn from_napi_value_inner(
    env: sys::napi_env,
    napi_val: sys::napi_value,
    finalize: Option<FinalizeFn>,
  ) -> napi::Result<Self> {
    let finalize_hint: *mut c_void = match finalize {
      Some(finalize) => Box::into_raw(Box::new(finalize)).cast(),
      None => ptr::null_mut(),
    };
    let finalize_hint_guard = scopeguard::guard(finalize_hint, |ptr| {
      if !ptr.is_null() {
        let finalize = unsafe { Box::<FinalizeFn>::from_raw(ptr.cast()) };
        finalize();
      }
    });

    if napi_val.is_null() {
      return Err(napi::Error::from_status(Status::FunctionExpected));
    }

    let error_resolver = ERROR_RESOLVER.with(|cell| -> napi::Result<_> {
      if let Some(resolver) = cell.get() {
        return Ok(resolver.clone());
      }
      let resolver = unsafe { JsCallback::new(env)? };
      Ok(cell.get_or_init(|| resolver).clone())
    })?;

    let mut async_resource_name = ptr::null_mut();
    check_status!(
      unsafe {
        sys::napi_create_string_utf8(
          env,
          TSFN_ASYNC_RESOURCE_NAME.as_ptr(),
          TSFN_ASYNC_RESOURCE_NAME.count_bytes() as isize,
          &mut async_resource_name,
        )
      },
      "Create async resource name in ThreadsafeFunction failed"
    )?;

    let handle = ThreadsafeFunctionHandle::null();
    let finalize_data_guard =
      scopeguard::guard(Arc::downgrade(&handle).into_raw(), |data| unsafe {
        drop(Weak::from_raw(data));
      });
    let mut raw_tsfn = ptr::null_mut();
    check_status!(
      unsafe {
        sys::napi_create_threadsafe_function(
          env,
          napi_val,
          ptr::null_mut(),
          async_resource_name,
          0,
          1,
          (*finalize_data_guard).cast_mut().cast(),
          Some(thread_finalize_cb),
          *finalize_hint_guard,
          Some(call_js_cb),
          &mut raw_tsfn,
        )
      },
      "Create threadsafe function failed"
    )?;
    // Ownership of `finalize_data` and `finalize_hint` transferred to Node-API;
    // `handle` now releases the TSFN (running `thread_finalize_cb`) on drop.
    scopeguard::ScopeGuard::into_inner(finalize_data_guard);
    scopeguard::ScopeGuard::into_inner(finalize_hint_guard);
    handle.set_raw(raw_tsfn);

    check_status!(
      unsafe { sys::napi_unref_threadsafe_function(env, raw_tsfn) },
      "Unref threadsafe function failed"
    )?;

    Ok(Self {
      handle,
      error_resolver,
    })
  }

  async fn resolve_error(&self, err: napi::Error) -> Error {
    let fallback = err.to_string();
    let (tx, rx) = tokio::sync::oneshot::channel::<rspack_error::Error>();
    if !self.error_resolver.try_call(Box::new(move |env| {
      let err = err.to_rspack_error(&env);
      let _ = tx.send(err);
    })) {
      return rspack_error::error!("{fallback}");
    }
    rx.await
      .unwrap_or_else(|_| rspack_error::error!("{fallback}"))
  }

  fn call_raw(&self, args: DynJsArgs, on_return: ReturnHandler) -> Result<()> {
    let mut pending = Some((args, on_return));
    let mut reclaimed: Option<Box<CallData>> = None;
    let status = self.handle.with_read_aborted(|aborted| {
      if aborted {
        return sys::Status::napi_closing;
      }
      let (args, on_return) = pending.take().expect("pending call data present");
      let raw = Box::into_raw(Box::new(CallData { args, on_return }));
      let status = unsafe {
        sys::napi_call_threadsafe_function(
          self.handle.get_raw(),
          raw.cast(),
          sys::ThreadsafeFunctionCallMode::nonblocking,
        )
      };
      if status != sys::Status::napi_ok {
        // Ownership did not transfer to Node-API; reclaim and drop outside the lock.
        reclaimed = Some(unsafe { Box::from_raw(raw) });
      }
      status
    });
    drop(reclaimed);
    drop(pending);
    if status != sys::Status::napi_ok {
      return Err(tsfn_call_error(Status::from(status)));
    }
    Ok(())
  }

  fn call_with_return<D: 'static + FromNapiValue>(
    &self,
    args: DynJsArgs,
  ) -> Result<Receiver<Result<D>>> {
    let (tx, rx) = channel::<Result<D>>();
    self.call_raw(
      args,
      Box::new(move |r, env| {
        let r = convert_napi_return::<D>(r, &env);
        let _ = tx.send(r);
      }),
    )?;
    Ok(rx)
  }

  async fn await_tsfn_promise<R: 'static + FromNapiValue>(
    &self,
    rx: Receiver<Result<Promise<R>>>,
  ) -> Result<R> {
    match await_tsfn_receiver(rx).await {
      Ok(r) => match r.await {
        Ok(r) => Ok(r),
        Err(err) => Err(self.resolve_error(err).await),
      },
      Err(err) => Err(err),
    }
  }

  async fn call_with_sync<T, R>(&self, value: T) -> Result<R>
  where
    T: 'static + JsValuesTupleIntoVec,
    R: 'static + FromNapiValue,
  {
    let rx = self.call_with_return::<R>(DynJsArgs(Box::new(value)))?;
    await_tsfn_receiver(rx).await
  }

  async fn call_with_promise<T, R>(&self, value: T) -> Result<R>
  where
    T: 'static + JsValuesTupleIntoVec,
    R: 'static + FromNapiValue,
  {
    let rx = self.call_with_return::<Promise<R>>(DynJsArgs(Box::new(value)))?;
    self.await_tsfn_promise(rx).await
  }
}

fn convert_napi_return<D: 'static + FromNapiValue>(
  r: napi::Result<Unknown<'static>>,
  env: &Env,
) -> Result<D> {
  match r {
    Err(err) => Err(err.to_rspack_error(env)),
    Ok(o) => {
      let raw_env = env.raw();
      let return_value = o.raw();
      unsafe { D::from_napi_value(raw_env, return_value) }.map_err(|e| pretty_type_error(o, e))
    }
  }
}

async fn await_tsfn_receiver<D>(rx: Receiver<Result<D>>) -> Result<D> {
  rx.await.map_err(|_| tsfn_closed_error())?
}

impl<T: 'static + JsValuesTupleIntoVec, R> FromNapiValue for ThreadsafeFunction<T, R> {
  unsafe fn from_napi_value(env: sys::napi_env, napi_val: sys::napi_value) -> napi::Result<Self> {
    Ok(Self {
      inner: unsafe { ThreadsafeFunctionInner::from_napi_value_inner(env, napi_val, None)? },
      _data: PhantomData,
    })
  }
}

impl<T: 'static + JsValuesTupleIntoVec, R> ThreadsafeFunction<T, R> {
  /// Runs `finalize` on the owning JS thread when N-API finalizes the TSFN, or
  /// during construction if it fails. The callback may own thread-local data;
  /// it must not retain the TSFN itself and prevent its finalization.
  /// The callback must not panic, since finalization runs through N-API.
  ///
  /// # Safety
  /// `env` and `napi_val` must be valid on the calling JS thread.
  pub unsafe fn from_napi_value_with_finalize(
    env: sys::napi_env,
    napi_val: sys::napi_value,
    finalize: impl FnOnce() + 'static,
  ) -> napi::Result<Self> {
    Ok(Self {
      inner: unsafe {
        ThreadsafeFunctionInner::from_napi_value_inner(env, napi_val, Some(Box::new(finalize)))?
      },
      _data: PhantomData,
    })
  }
}

impl FromNapiValue for DynThreadsafeFunction {
  unsafe fn from_napi_value(env: sys::napi_env, napi_val: sys::napi_value) -> napi::Result<Self> {
    Ok(Self {
      inner: unsafe { ThreadsafeFunctionInner::from_napi_value_inner(env, napi_val, None)? },
    })
  }
}

impl DynThreadsafeFunction {
  /// Runs `finalize` on the owning JS thread when N-API finalizes the TSFN, or
  /// during construction if it fails. The callback may own thread-local data;
  /// it must not retain the TSFN itself and prevent its finalization.
  /// The callback must not panic, since finalization runs through N-API.
  ///
  /// # Safety
  /// `env` and `napi_val` must be valid on the calling JS thread.
  pub unsafe fn from_napi_value_with_finalize(
    env: sys::napi_env,
    napi_val: sys::napi_value,
    finalize: impl FnOnce() + 'static,
  ) -> napi::Result<Self> {
    Ok(Self {
      inner: unsafe {
        ThreadsafeFunctionInner::from_napi_value_inner(env, napi_val, Some(Box::new(finalize)))?
      },
    })
  }

  /// Call the JS function.
  #[inline]
  pub fn call_with_sync<T, R>(&self, value: T) -> impl Future<Output = Result<R>>
  where
    T: 'static + JsValuesTupleIntoVec,
    R: 'static + FromNapiValue,
  {
    self.inner.call_with_sync(value)
  }

  /// Call the JS function.
  /// If `Promise<T>` is returned, it will be awaited and its value `T` will be returned.
  /// Otherwise, an [napi::Error] is returned.
  #[inline]
  pub fn call_with_promise<T, R>(&self, value: T) -> impl Future<Output = Result<R>>
  where
    T: 'static + JsValuesTupleIntoVec,
    R: 'static + FromNapiValue,
  {
    self.inner.call_with_promise(value)
  }
}

impl<T: 'static + JsValuesTupleIntoVec, R: 'static + FromNapiValue> ThreadsafeFunction<T, R> {
  /// Call the JS function.
  #[inline]
  pub fn call_with_sync(&self, value: T) -> impl Future<Output = Result<R>> {
    self.inner.call_with_sync(value)
  }
}

impl<T: 'static + JsValuesTupleIntoVec, R: 'static + FromNapiValue>
  ThreadsafeFunction<T, Promise<R>>
{
  /// Call the JS function.
  /// If `Promise<T>` is returned, it will be awaited and its value `T` will be returned.
  /// Otherwise, an [napi::Error] is returned.
  #[inline]
  pub fn call_with_promise(&self, value: T) -> impl Future<Output = Result<R>> {
    self.inner.call_with_promise(value)
  }
}

impl<T: 'static + JsValuesTupleIntoVec, R> ValidateNapiValue for ThreadsafeFunction<T, R> {}

impl ValidateNapiValue for DynThreadsafeFunction {}

impl<T: 'static + JsValuesTupleIntoVec, R> TypeName for ThreadsafeFunction<T, R> {
  fn type_name() -> &'static str {
    "ThreadsafeFunction"
  }

  fn value_type() -> napi::ValueType {
    ValueType::Function
  }
}

impl TypeName for DynThreadsafeFunction {
  fn type_name() -> &'static str {
    "ThreadsafeFunction"
  }

  fn value_type() -> napi::ValueType {
    ValueType::Function
  }
}

fn pretty_type_error(return_value: Unknown, error: napi::Error) -> rspack_error::Error {
  let expected_type = match error.status {
    Status::ObjectExpected => "object",
    Status::StringExpected => "string",
    Status::FunctionExpected => "function",
    Status::NumberExpected => "number",
    Status::BooleanExpected => "boolean",
    Status::ArrayExpected => "Array",
    Status::BigintExpected => "bigint",
    Status::DateExpected => "Date",
    Status::ArrayBufferExpected => "ArrayBuffer",
    _ => return rspack_error::error!("{}", error),
  };
  let reason = match return_value.get_type() {
    Ok(return_value_type) => {
      let return_value_type_str = match return_value_type {
        ValueType::Undefined => "undefined",
        ValueType::Null => "null",
        ValueType::Boolean => "boolean",
        ValueType::Number => "number",
        ValueType::String => "string",
        ValueType::Symbol => "symbol",
        ValueType::Object => "object",
        ValueType::Function => "function",
        ValueType::External => "external",
        ValueType::BigInt => "bigint",
        _ => "unknown",
      };
      format!(
        "TypeError: Expected return a '{expected_type}' value, but received `{return_value_type_str}`"
      )
    }
    Err(_) => format!("TypeError: Expected return a '{expected_type}' value"),
  };
  rspack_error::error!(reason)
}

#[cfg(allocative)]
impl<T: 'static + JsValuesTupleIntoVec, R> rspack_allocative::Allocative
  for ThreadsafeFunction<T, R>
{
  fn visit<'a, 'b: 'a>(&self, visitor: &'a mut rspack_allocative::Visitor<'b>) {
    let mut visitor = visitor.enter_self(self);
    visitor.visit_field(rspack_allocative::Key::new("inner"), &self.inner.handle);
    // PhantomData owns no T/R values.
    visitor.exit();
  }
}
#[cfg(allocative)]
impl rspack_allocative::Allocative for DynThreadsafeFunction {
  fn visit<'a, 'b: 'a>(&self, visitor: &'a mut rspack_allocative::Visitor<'b>) {
    let mut visitor = visitor.enter_self(self);
    visitor.visit_field(rspack_allocative::Key::new("inner"), &self.inner.handle);
    visitor.exit();
  }
}
