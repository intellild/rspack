use std::{
  cell::RefCell,
  rc::{Rc, Weak},
  sync::LazyLock,
};

use napi::{
  Env, JsString, JsValue, Property, PropertyAttributes, Unknown,
  bindgen_prelude::{
    Array, FromNapiMutRef, FromNapiRef, FromNapiValue, JsObjectValue, Object, ToNapiValue,
    ValidateNapiValue,
  },
};
use rspack_core::{
  CompilationAssets, CompilerId, FreezeLock, ModuleIdentifier, Reflector, WeakBindingCell,
};
use rspack_intern::{Atom, AtomMap};
use rspack_napi::unknown_to_json_value;
use rustc_hash::FxHashSet;

use crate::module::ModuleHandle;

// Record<string, Source>
#[napi]
pub struct Assets {
  i: WeakBindingCell<FreezeLock<CompilationAssets>>,
}

impl Assets {
  pub fn new(i: WeakBindingCell<FreezeLock<CompilationAssets>>) -> Self {
    Self { i }
  }

  fn with_ref<T>(&self, f: impl FnOnce(&CompilationAssets) -> napi::Result<T>) -> napi::Result<T> {
    match self.i.upgrade() {
      Some(reference) => {
        let assets = reference.as_ref().read();
        f(&assets)
      }
      None => Err(napi::Error::from_reason(
        "Unable to access assets. The assets has been dropped by Rust.".to_string(),
      )),
    }
  }
}

#[napi]
impl Assets {
  #[napi]
  pub fn keys<'a>(&self, env: &'a Env) -> napi::Result<Vec<JsString<'a>>> {
    self.with_ref(|assets| {
      assets
        .keys()
        .map(|s| env.create_string(s))
        .collect::<napi::Result<Vec<JsString>>>()
    })
  }
}

static KNOWN_BUILD_INFO_FIELD_NAMES: LazyLock<FxHashSet<&'static str>> = LazyLock::new(|| {
  FxHashSet::from_iter(vec![
    "assets",
    "fileDependencies",
    "contextDependencies",
    "missingDependencies",
    "buildDependencies",
  ])
});

fn extract_extras_from_jsobject(object: &Object<'_>) -> napi::Result<AtomMap<serde_json::Value>> {
  let mut extras = AtomMap::default();
  let names = Array::from_unknown(object.get_property_names()?.to_unknown())?;
  for index in 0..names.len() {
    if let Some(name) = names.get::<String>(index)?
      && !KNOWN_BUILD_INFO_FIELD_NAMES.contains(name.as_str())
    {
      let value = object.get_named_property::<Unknown>(&name)?;
      if let Some(json_value) = unknown_to_json_value(value)? {
        extras.insert(Atom::from(name), json_value);
      }
    }
  }
  Ok(extras)
}

#[napi]
pub struct KnownBuildInfo {
  module: Weak<ModuleHandle>,
  compiler_id: CompilerId,
  identifier: ModuleIdentifier,
  synced_extras_version: u32,
  synced_extras: AtomMap<u32>,
}

impl KnownBuildInfo {
  fn new(module: &Rc<ModuleHandle>) -> Self {
    Self {
      module: Rc::downgrade(module),
      compiler_id: module.compiler_id,
      identifier: module.identifier,
      synced_extras_version: 0,
      synced_extras: AtomMap::default(),
    }
  }

  fn is_in_sync(&self, extras: &rspack_core::BuildInfoExtras) -> bool {
    let current_version = extras.version();
    self.synced_extras_version == current_version
      && (current_version != 0 || self.synced_extras.is_empty() == extras.is_empty())
  }

  fn with_ref<T>(
    &self,
    f: impl FnOnce(&dyn rspack_core::Module) -> napi::Result<T>,
  ) -> napi::Result<T> {
    if let Some(module) = self.module.upgrade() {
      return module.with_local_ref(f);
    }
    ModuleHandle::with_module_by_id(self.compiler_id, &self.identifier, |_, module| f(module))
  }

  fn with_mut<T>(
    &self,
    f: impl FnOnce(&mut dyn rspack_core::Module) -> napi::Result<T>,
  ) -> napi::Result<T> {
    if let Some(module) = self.module.upgrade() {
      return module.with_mut(f);
    }
    Err(napi::Error::from_reason(format!(
      "Unable to modify module with id = {}. Currently, you can only modify the module in the loader in Rspack.",
      self.identifier
    )))
  }
}

#[napi(ts_args_type = "buildInfo: KnownBuildInfo", ts_return_type = "Assets")]
pub fn build_info_get_assets(build_info: Object<'_>) -> napi::Result<Reflector> {
  // Native references do not escape this synchronous getter.
  let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
  let wrapped_value: &KnownBuildInfo =
    unsafe { FromNapiRef::from_napi_ref(build_info.value().env, build_info.raw())? };
  wrapped_value.with_ref(|module| Ok(module.build_info().assets.reflector()))
}

#[napi(ts_args_type = "buildInfo: KnownBuildInfo, kind: number")]
pub fn build_info_get_dependencies<'env>(
  env: &'env Env,
  build_info: Object<'env>,
  kind: u32,
) -> napi::Result<Unknown<'env>> {
  // Native references do not escape this synchronous getter.
  let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
  let wrapped_value: &KnownBuildInfo =
    unsafe { FromNapiRef::from_napi_ref(env.raw(), build_info.raw())? };
  let result = wrapped_value.with_ref(|module| {
    let dependencies = &module.build_info().dependencies;
    let set = match kind {
      0 => &dependencies.file,
      1 => &dependencies.context,
      2 => &dependencies.missing,
      3 => &dependencies.build,
      _ => {
        return Err(napi::Error::from_reason(format!(
          "Invalid buildInfo dependency kind: {kind}"
        )));
      }
    };
    set
      .iter()
      .map(|dependency| env.create_string(dependency.as_str()))
      .collect::<napi::Result<Vec<JsString>>>()
  });
  let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), result)? };
  Ok(unsafe { Unknown::from_raw_unchecked(env.raw(), raw) })
}

#[napi(ts_args_type = "buildInfo: KnownBuildInfo")]
pub fn build_info_sync_extras<'env>(
  env: &'env Env,
  mut build_info: Object<'env>,
) -> napi::Result<Option<Vec<JsString<'env>>>> {
  sync_extras_to_jsobject_if_needed(env, &mut build_info)
}

#[napi(ts_args_type = "buildInfo: KnownBuildInfo, dirtyKeys?: string[] | null")]
pub fn build_info_commit_extras(
  env: &Env,
  build_info: Object<'_>,
  dirty_keys: Option<Vec<String>>,
) -> napi::Result<()> {
  unsafe {
    <&KnownBuildInfo>::validate(env.raw(), build_info.raw())?;
  }

  if let Some(keys) = dirty_keys {
    if keys.is_empty() {
      return Ok(());
    }
    // Reading custom properties can invoke user getters that re-enter
    // BuildInfo or the module cache. Finish that work before borrowing either.
    let mut changes = Vec::with_capacity(keys.len());
    for name in keys {
      if KNOWN_BUILD_INFO_FIELD_NAMES.contains(name.as_str()) {
        continue;
      }
      let json_value = if build_info.has_own_property(&name)? {
        let value = build_info.get_named_property::<Unknown>(&name)?;
        unknown_to_json_value(value)?
      } else {
        None
      };
      changes.push((Atom::from(name), json_value));
    }

    if changes.is_empty() {
      return Ok(());
    }

    let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
    let this: &mut KnownBuildInfo =
      unsafe { FromNapiMutRef::from_napi_mut_ref(env.raw(), build_info.raw())? };
    let (was_in_sync, updated) = this.with_mut(|module| {
      let extras = &mut module.build_result_mut().build_info_mut().extras;
      let was_in_sync = this.is_in_sync(extras);
      let applied = extras.apply_changes(changes);
      Ok((was_in_sync, applied))
    })?;
    if let Some(patch) = updated {
      for (key, entry_version) in patch.entries {
        match entry_version {
          Some(entry_version) => {
            this.synced_extras.insert(key, entry_version);
          }
          None => {
            this.synced_extras.remove(&key);
          }
        }
      }
      if was_in_sync {
        this.synced_extras_version = patch.version;
      }
    }
    return Ok(());
  }

  let is_stale = {
    let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
    let this: &KnownBuildInfo = unsafe { FromNapiRef::from_napi_ref(env.raw(), build_info.raw())? };
    this
      .with_ref(|module| Ok(!this.is_in_sync(&module.build_info().extras)))
      .unwrap_or(false)
  };
  if is_stale {
    return Ok(());
  }

  // Reading custom properties can invoke user getters that re-enter
  // BuildInfo or the module cache. Finish that work before borrowing either.
  let extras = extract_extras_from_jsobject(&build_info)?;

  let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
  let this: &mut KnownBuildInfo =
    unsafe { FromNapiMutRef::from_napi_mut_ref(env.raw(), build_info.raw())? };
  let updated = this.with_mut(|module| {
    let build_info = module.build_result_mut().build_info_mut();
    if build_info.extras.replace(extras) {
      Ok(Some((
        build_info.extras.version(),
        build_info.extras.snapshot_versions(),
      )))
    } else {
      Ok(None)
    }
  })?;
  if let Some((version, synced_extras)) = updated {
    this.synced_extras_version = version;
    this.synced_extras = synced_extras;
  }
  Ok(())
}

// KnownBuildInfo & Record<string, any>
pub struct BuildInfo<'a> {
  module: &'a Rc<ModuleHandle>,
}

impl<'a> BuildInfo<'a> {
  pub(crate) fn new(module: &'a Rc<ModuleHandle>) -> Self {
    Self { module }
  }

  pub fn get_jsobject(self, env: &Env) -> napi::Result<Object<'_>> {
    let raw_env = env.raw();
    let napi_val = unsafe { ToNapiValue::to_napi_value(raw_env, self)? };
    Ok(Object::from_raw(raw_env, napi_val))
  }
}

fn push_extra_property(
  raw_env: napi::sys::napi_env,
  key: &Atom,
  value: &serde_json::Value,
  properties: &mut Vec<Property>,
) -> napi::Result<()> {
  let napi_val = unsafe { ToNapiValue::to_napi_value(raw_env, value)? };
  properties.push(
    Property::new()
      .with_utf8_name(key.as_str())?
      .with_value(&unsafe { Object::from_raw(raw_env, napi_val) })
      .with_property_attributes(
        PropertyAttributes::Writable
          | PropertyAttributes::Enumerable
          | PropertyAttributes::Configurable,
      ),
  );
  Ok(())
}

fn sync_extras_to_jsobject_if_needed<'env>(
  env: &'env Env,
  object: &mut Object<'env>,
) -> napi::Result<Option<Vec<JsString<'env>>>> {
  let raw_env = env.raw();
  let stale_keys = {
    let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
    let known: &KnownBuildInfo = unsafe { FromNapiRef::from_napi_ref(raw_env, object.raw())? };
    match known.with_ref(|module| {
      let extras = &module.build_info().extras;
      if known.is_in_sync(extras) {
        return Ok(None);
      }
      Ok(Some(
        known
          .synced_extras
          .keys()
          .filter(|key| !extras.contains_key(*key))
          .cloned()
          .collect::<Vec<_>>(),
      ))
    }) {
      Ok(Some(stale_keys)) => stale_keys,
      Ok(None) | Err(_) => return Ok(None),
    }
  };

  let mut touched_keys = Vec::with_capacity(stale_keys.len());
  for key in &stale_keys {
    let key_str = key.as_str();
    if !KNOWN_BUILD_INFO_FIELD_NAMES.contains(key_str) && object.has_own_property(key_str)? {
      object.delete_named_property(key_str)?;
      touched_keys.push(env.create_string(key_str)?);
    }
  }

  let (synced_version, synced_extras) = BUILD_INFO_PROPERTIES_BUFFER.with(|ref_cell| {
    let mut properties = ref_cell.borrow_mut();
    properties.clear();
    let state = {
      let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
      let known: &KnownBuildInfo = unsafe { FromNapiRef::from_napi_ref(raw_env, object.raw())? };
      known.with_ref(|module| {
        let extras = &module.build_info().extras;
        for (key, value, entry_version) in extras.iter_with_version() {
          if known.synced_extras.get(key) != Some(&entry_version) {
            push_extra_property(raw_env, key, value, &mut properties)?;
            touched_keys.push(env.create_string(key.as_str())?);
          }
        }
        Ok((extras.version(), extras.snapshot_versions()))
      })?
    };
    if !properties.is_empty() {
      object.define_properties(&properties)?;
    }
    Ok::<_, napi::Error>(state)
  })?;

  let _borrow_scope = unsafe { napi::bindgen_prelude::NativeBorrowScope::new() };
  let known: &mut KnownBuildInfo =
    unsafe { FromNapiMutRef::from_napi_mut_ref(raw_env, object.raw())? };
  known.synced_extras_version = synced_version;
  known.synced_extras = synced_extras;
  Ok(Some(touched_keys))
}

thread_local! {
  static BUILD_INFO_PROPERTIES_BUFFER: RefCell<Vec<Property>> = const { RefCell::new(Vec::new()) };
}

impl ToNapiValue for BuildInfo<'_> {
  unsafe fn to_napi_value(
    env: napi::sys::napi_env,
    val: Self,
  ) -> napi::Result<napi::sys::napi_value> {
    unsafe {
      let known = KnownBuildInfo::new(val.module);
      let napi_val = ToNapiValue::to_napi_value(env, known)?;
      let mut object = Object::from_raw(env, napi_val);

      let (synced_version, synced_extras) = BUILD_INFO_PROPERTIES_BUFFER.with(|ref_cell| {
        let mut properties = ref_cell.borrow_mut();
        properties.clear();
        let state = val.module.with_local_ref(|module| {
          let extras = &module.build_info().extras;
          properties.reserve(extras.len());
          for (key, value) in extras.iter() {
            push_extra_property(env, key, value, &mut properties)?;
          }
          Ok((extras.version(), extras.snapshot_versions()))
        })?;
        if !properties.is_empty() {
          object.define_properties(&properties)?;
        }
        Ok::<_, napi::Error>(state)
      })?;

      let _borrow_scope = napi::bindgen_prelude::NativeBorrowScope::new();
      let known: &mut KnownBuildInfo = FromNapiMutRef::from_napi_mut_ref(env, object.raw())?;
      known.synced_extras_version = synced_version;
      known.synced_extras = synced_extras;

      Ok(napi_val)
    }
  }
}
