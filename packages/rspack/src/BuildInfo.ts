import util from 'node:util';
import binding from '@rspack/binding';
import type { Source } from 'webpack-sources';
import {
  BUILD_INFO_ASSETS_SYMBOL,
  BUILD_INFO_BUILD_DEPENDENCIES_SYMBOL,
  BUILD_INFO_CONTEXT_DEPENDENCIES_SYMBOL,
  BUILD_INFO_FILE_DEPENDENCIES_SYMBOL,
  BUILD_INFO_MISSING_DEPENDENCIES_SYMBOL,
  COMMIT_CUSTOM_FIELDS_SYMBOL,
} from './util/symbols';

const $assets: unique symbol = Symbol('assets');

declare module '@rspack/binding' {
  interface Assets {
    [$assets]: Record<string, Source>;
  }

  interface KnownBuildInfo {
    [BUILD_INFO_ASSETS_SYMBOL]: binding.Assets;
    [BUILD_INFO_FILE_DEPENDENCIES_SYMBOL]: string[];
    [BUILD_INFO_CONTEXT_DEPENDENCIES_SYMBOL]: string[];
    [BUILD_INFO_MISSING_DEPENDENCIES_SYMBOL]: string[];
    [BUILD_INFO_BUILD_DEPENDENCIES_SYMBOL]: string[];
    [COMMIT_CUSTOM_FIELDS_SYMBOL](): void;
    assets: Record<string, Source>;
    fileDependencies: Set<string>;
    contextDependencies: Set<string>;
    missingDependencies: Set<string>;
    buildDependencies: Set<string>;
  }
}

const knownBuildInfoFields: Set<string> = new Set([
  'assets',
  'fileDependencies',
  'contextDependencies',
  'missingDependencies',
  'buildDependencies',
]);

const knownBuildInfoSymbols: Set<symbol> = new Set([
  BUILD_INFO_ASSETS_SYMBOL,
  BUILD_INFO_FILE_DEPENDENCIES_SYMBOL,
  BUILD_INFO_CONTEXT_DEPENDENCIES_SYMBOL,
  BUILD_INFO_MISSING_DEPENDENCIES_SYMBOL,
  BUILD_INFO_BUILD_DEPENDENCIES_SYMBOL,
  COMMIT_CUSTOM_FIELDS_SYMBOL,
]);

const proxyToTarget = new WeakMap<object, binding.KnownBuildInfo>();
const dirtyKeysByTarget = new WeakMap<binding.KnownBuildInfo, Set<string>>();

const unwrapTarget = (value: unknown): binding.KnownBuildInfo => {
  if (value !== null && typeof value === 'object') {
    return proxyToTarget.get(value) ?? (value as binding.KnownBuildInfo);
  }
  return value as binding.KnownBuildInfo;
};

const isCustomExtraKey = (prop: string | symbol): prop is string =>
  typeof prop === 'string' && !knownBuildInfoFields.has(prop);

const markDirty = (target: binding.KnownBuildInfo, key: string) => {
  let dirty = dirtyKeysByTarget.get(target);
  if (dirty === undefined) {
    dirty = new Set();
    dirtyKeysByTarget.set(target, dirty);
  }
  dirty.add(key);
};

const syncTargetExtras = (target: binding.KnownBuildInfo) => {
  const syncedKeys = binding.buildInfoSyncExtras(target);
  if (syncedKeys !== null && syncedKeys !== undefined) {
    const dirty = dirtyKeysByTarget.get(target);
    if (dirty !== undefined) {
      for (let i = 0; i < syncedKeys.length; i++) {
        dirty.delete(syncedKeys[i]);
      }
      if (dirty.size === 0) {
        dirtyKeysByTarget.delete(target);
      }
    }
  }
};

const commitTargetDirtyFields = (target: binding.KnownBuildInfo) => {
  const dirty = dirtyKeysByTarget.get(target);
  if (dirty === undefined || dirty.size === 0) {
    if (dirty !== undefined) {
      dirtyKeysByTarget.delete(target);
    }
    return;
  }
  const keys = [...dirty];
  binding.buildInfoCommitExtras(target, keys);
  for (let i = 0; i < keys.length; i++) {
    dirty.delete(keys[i]);
  }
  if (dirty.size === 0) {
    dirtyKeysByTarget.delete(target);
  }
};

// Shared own descriptors installed on every KnownBuildInfo target.
// Preserve symbol order for Reflect.ownKeys: buildInfoKeys then commitKey.
const knownBuildInfoProperties: PropertyDescriptorMap = {
  [BUILD_INFO_ASSETS_SYMBOL]: {
    enumerable: false,
    configurable: true,
    get(this: binding.KnownBuildInfo): binding.Assets {
      return binding.buildInfoGetAssets(unwrapTarget(this));
    },
  },
  [BUILD_INFO_FILE_DEPENDENCIES_SYMBOL]: {
    enumerable: false,
    configurable: true,
    get(this: binding.KnownBuildInfo): string[] {
      return binding.buildInfoGetDependencies(
        unwrapTarget(this),
        0,
      ) as string[];
    },
  },
  [BUILD_INFO_CONTEXT_DEPENDENCIES_SYMBOL]: {
    enumerable: false,
    configurable: true,
    get(this: binding.KnownBuildInfo): string[] {
      return binding.buildInfoGetDependencies(
        unwrapTarget(this),
        1,
      ) as string[];
    },
  },
  [BUILD_INFO_MISSING_DEPENDENCIES_SYMBOL]: {
    enumerable: false,
    configurable: true,
    get(this: binding.KnownBuildInfo): string[] {
      return binding.buildInfoGetDependencies(
        unwrapTarget(this),
        2,
      ) as string[];
    },
  },
  [BUILD_INFO_BUILD_DEPENDENCIES_SYMBOL]: {
    enumerable: false,
    configurable: true,
    get(this: binding.KnownBuildInfo): string[] {
      return binding.buildInfoGetDependencies(
        unwrapTarget(this),
        3,
      ) as string[];
    },
  },
  [COMMIT_CUSTOM_FIELDS_SYMBOL]: {
    enumerable: false,
    configurable: true,
    writable: false,
    value(this: binding.KnownBuildInfo) {
      if (this !== null && typeof this === 'object') {
        const target = proxyToTarget.get(this);
        if (target !== undefined) {
          commitTargetDirtyFields(target);
          return;
        }
      }
      binding.buildInfoCommitExtras(this, undefined);
    },
  },
};

const buildInfoProxyHandler: ProxyHandler<binding.KnownBuildInfo> = {
  get(target, prop, receiver) {
    const custom = isCustomExtraKey(prop);
    if (custom) {
      syncTargetExtras(target);
    }
    const actualReceiver =
      !custom &&
      receiver !== null &&
      typeof receiver === 'object' &&
      proxyToTarget.get(receiver) === target
        ? target
        : receiver;
    const value = Reflect.get(target, prop, actualReceiver);
    if (
      custom &&
      value !== null &&
      typeof value === 'object' &&
      Object.hasOwn(target, prop)
    ) {
      markDirty(target, prop);
    }
    return value;
  },
  set(target, prop, value, receiver) {
    const isDirectReceiver =
      receiver !== null &&
      typeof receiver === 'object' &&
      proxyToTarget.get(receiver) === target;
    const custom = isCustomExtraKey(prop);
    if (custom) {
      syncTargetExtras(target);
    }
    const ok = Reflect.set(
      target,
      prop,
      value,
      isDirectReceiver ? target : receiver,
    );
    if (ok && isDirectReceiver && custom) {
      markDirty(target, prop);
    }
    return ok;
  },
  has(target, prop) {
    if (isCustomExtraKey(prop)) {
      syncTargetExtras(target);
    }
    return Reflect.has(target, prop);
  },
  deleteProperty(target, prop) {
    const custom = isCustomExtraKey(prop);
    if (custom) {
      syncTargetExtras(target);
    }
    const ok = Reflect.deleteProperty(target, prop);
    if (ok && custom) {
      markDirty(target, prop);
    }
    return ok;
  },
  ownKeys(target) {
    syncTargetExtras(target);
    return Reflect.ownKeys(target);
  },
  getOwnPropertyDescriptor(target, prop) {
    if (isCustomExtraKey(prop)) {
      syncTargetExtras(target);
    }
    return Reflect.getOwnPropertyDescriptor(target, prop);
  },
  defineProperty(target, prop, descriptor) {
    const custom = isCustomExtraKey(prop);
    if (custom) {
      syncTargetExtras(target);
    }
    const ok = Reflect.defineProperty(target, prop, descriptor);
    if (ok && custom) {
      markDirty(target, prop);
    }
    return ok;
  },
  preventExtensions(target) {
    syncTargetExtras(target);
    return Reflect.preventExtensions(target);
  },
};

export const createBuildInfoProxy = (
  target: binding.KnownBuildInfo,
): binding.BuildInfo => {
  Object.defineProperties(target, knownBuildInfoProperties);
  const proxy = new Proxy(target, buildInfoProxyHandler) as binding.BuildInfo;
  proxyToTarget.set(proxy, target);
  return proxy;
};

export const copyBuildInfoFields = (
  buildInfo: binding.BuildInfo,
  input: object,
) => {
  const inputRecord = input as Record<PropertyKey, unknown>;
  const target = proxyToTarget.get(buildInfo);
  if (target !== undefined) {
    const targetRecord = target as unknown as Record<PropertyKey, unknown>;
    for (const key of Reflect.ownKeys(input)) {
      if (
        key === 'assets' ||
        (typeof key === 'symbol' && knownBuildInfoSymbols.has(key))
      ) {
        continue;
      }
      targetRecord[key] = inputRecord[key];
      if (isCustomExtraKey(key)) {
        markDirty(target, key);
      }
    }
    return;
  }
  for (const key of Reflect.ownKeys(input)) {
    if (
      key === 'assets' ||
      (typeof key === 'symbol' && knownBuildInfoSymbols.has(key))
    ) {
      continue;
    }
    (buildInfo as Record<PropertyKey, unknown>)[key] = inputRecord[key];
  }
};

Object.defineProperty(binding.KnownBuildInfo.prototype, util.inspect.custom, {
  enumerable: true,
  configurable: true,
  value(this: binding.KnownBuildInfo): any {
    const target = unwrapTarget(this);
    syncTargetExtras(target);
    return {
      ...target,
      assets: this.assets,
      fileDependencies: this.fileDependencies,
      contextDependencies: this.contextDependencies,
      missingDependencies: this.missingDependencies,
      buildDependencies: this.buildDependencies,
    };
  },
});

Object.defineProperty(binding.KnownBuildInfo.prototype, 'assets', {
  enumerable: true,
  configurable: true,
  get(this: binding.KnownBuildInfo): Record<string, Source> {
    if (this[BUILD_INFO_ASSETS_SYMBOL][$assets]) {
      return this[BUILD_INFO_ASSETS_SYMBOL][$assets];
    }
    const assets = new Proxy(Object.create(null), {
      ownKeys: () => {
        return this[BUILD_INFO_ASSETS_SYMBOL].keys();
      },
      getOwnPropertyDescriptor() {
        return {
          enumerable: true,
          configurable: true,
        };
      },
    }) as Record<string, Source>;
    Object.defineProperty(this[BUILD_INFO_ASSETS_SYMBOL], $assets, {
      enumerable: false,
      configurable: true,
      value: assets,
    });
    return assets;
  },
});

Object.defineProperty(binding.KnownBuildInfo.prototype, 'fileDependencies', {
  enumerable: true,
  configurable: true,
  get(this: binding.KnownBuildInfo): Set<string> {
    return new Set(this[BUILD_INFO_FILE_DEPENDENCIES_SYMBOL]);
  },
});

Object.defineProperty(binding.KnownBuildInfo.prototype, 'contextDependencies', {
  enumerable: true,
  configurable: true,
  get(this: binding.KnownBuildInfo): Set<string> {
    return new Set(this[BUILD_INFO_CONTEXT_DEPENDENCIES_SYMBOL]);
  },
});

Object.defineProperty(binding.KnownBuildInfo.prototype, 'missingDependencies', {
  enumerable: true,
  configurable: true,
  get(this: binding.KnownBuildInfo): Set<string> {
    return new Set(this[BUILD_INFO_MISSING_DEPENDENCIES_SYMBOL]);
  },
});

Object.defineProperty(binding.KnownBuildInfo.prototype, 'buildDependencies', {
  enumerable: true,
  configurable: true,
  get(this: binding.KnownBuildInfo): Set<string> {
    return new Set(this[BUILD_INFO_BUILD_DEPENDENCIES_SYMBOL]);
  },
});

export type { BuildInfo } from '@rspack/binding';

export const commitCustomFieldsToRust = (buildInfo: binding.BuildInfo) => {
  // Sync dirty custom buildInfo fields to the Rust side for later persistent caching by Rust.
  const target = proxyToTarget.get(buildInfo);
  if (target !== undefined) {
    commitTargetDirtyFields(target);
    return;
  }
  if (Object.keys(buildInfo).some((key) => !knownBuildInfoFields.has(key))) {
    buildInfo[COMMIT_CUSTOM_FIELDS_SYMBOL]();
  }
};

export const pickCustomBuildInfoFields = (
  buildInfo: Record<string, unknown> | undefined,
): Record<string, unknown> => {
  if (!buildInfo) {
    return {};
  }
  const target = proxyToTarget.get(buildInfo);
  const source = target ?? buildInfo;
  if (target !== undefined) {
    syncTargetExtras(target);
  }
  const custom: Record<string, unknown> = {};
  for (const key of Object.keys(source)) {
    if (!knownBuildInfoFields.has(key)) {
      custom[key] = (source as Record<string, unknown>)[key];
    }
  }
  return custom;
};

export const replaceCustomBuildInfoFields = (
  buildInfo: Record<string, unknown>,
  custom: Record<string, unknown>,
) => {
  const target = proxyToTarget.get(buildInfo);
  if (target !== undefined) {
    syncTargetExtras(target);
    const targetRecord = target as unknown as Record<string, unknown>;
    for (const key of Object.keys(targetRecord)) {
      if (!knownBuildInfoFields.has(key) && !Object.hasOwn(custom, key)) {
        delete targetRecord[key];
        markDirty(target, key);
      }
    }
    for (const key of Object.keys(custom)) {
      if (!knownBuildInfoFields.has(key)) {
        const nextValue = custom[key];
        if (
          !Object.hasOwn(targetRecord, key) ||
          !Object.is(targetRecord[key], nextValue) ||
          (nextValue !== null && typeof nextValue === 'object')
        ) {
          targetRecord[key] = nextValue;
          markDirty(target, key);
        }
      }
    }
    return;
  }
  for (const key of Object.keys(buildInfo)) {
    if (!knownBuildInfoFields.has(key) && !Object.hasOwn(custom, key)) {
      delete buildInfo[key];
    }
  }
  Object.assign(buildInfo, custom);
};
