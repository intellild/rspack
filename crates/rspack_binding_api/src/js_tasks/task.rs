use std::sync::Arc;

use napi::{
  Env, JsValue,
  bindgen_prelude::{FromNapiValue, Unknown},
};
use napi_derive::napi;
use rspack_core::{LoaderContext, RunnerContext};
use rspack_error::{Error, Result, error};
use rspack_napi::NapiErrorToRspackErrorExt;
use tokio::sync::oneshot;

use crate::plugins::js_loader::{JsLoaderRunRequest, JsLoaderRunResult, WorkerLoaderContextData};

#[napi(object_from_js = false)]
pub enum JsTask {
  Loader { request: JsLoaderRunRequest },
}

pub(super) enum PendingTaskReply {
  Loader(oneshot::Sender<Result<JsLoaderRunResult>>),
}

impl PendingTaskReply {
  pub(super) fn complete_from_napi(self, env: &Env, value: Unknown<'_>) {
    match self {
      Self::Loader(sender) => {
        let outcome = unsafe { JsLoaderRunResult::from_napi_value(env.raw(), value.raw()) }
          .map_err(|error| error.to_rspack_error(env));
        let _ = sender.send(outcome);
      }
    }
  }

  pub(super) fn fail_error(self, err: Error) {
    match self {
      Self::Loader(sender) => {
        let _ = sender.send(Err(err));
      }
    }
  }

  pub(super) fn fail(self, message: &str) {
    self.fail_error(error!("{message}"));
  }
}

impl JsTask {
  pub(crate) fn try_from_loader_context(
    loader_context: &mut LoaderContext<RunnerContext>,
    execution_span: std::ops::Range<usize>,
    compiler_thread_id: u32,
    worker_options: Option<&Arc<[u8]>>,
  ) -> Result<(Self, oneshot::Receiver<Result<JsLoaderRunResult>>)> {
    let (result, reply) = oneshot::channel();
    let worker_context = WorkerLoaderContextData {
      compiler_id: loader_context.context.compiler_id(),
      compilation_id: loader_context.context.compilation_id(),
      compiler_thread_id,
      options_serialized: worker_options.cloned(),
      result: Some(result),
    };
    let request = JsLoaderRunRequest::try_from_loader_context(
      loader_context,
      execution_span,
      Some(worker_context),
      true,
    )?;
    Ok((Self::Loader { request }, reply))
  }

  pub(super) fn into_pending(mut self) -> (Self, PendingTaskReply) {
    match &mut self {
      Self::Loader { request } => {
        let sender = request
          .context
          .take_worker_result()
          .expect("loader task is missing result channel");
        (self, PendingTaskReply::Loader(sender))
      }
    }
  }

  pub(super) fn fail(self, message: &str) {
    match self {
      Self::Loader { mut request } => {
        if let Some(result) = request.context.take_worker_result() {
          let _ = result.send(Err(error!("{message}")));
        }
      }
    }
  }
}
