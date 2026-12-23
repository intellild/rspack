import {
  completeAndTryPopJsTask,
  type JsTask,
  relayJsTaskWake,
  subscribeJsTasks,
} from '@rspack/binding';
import { bindingHelpers } from '../util/bindingHelpers';
import type { WorkerTaskHandlers, WorkerThreadData } from './types';

const MAX_DRAIN_STREAK = 64;
const MAX_DRAIN_STREAK_DURING_REENTRY = 8;

let activeSlots = 0;
let activeHandlers: WorkerTaskHandlers | undefined;

function kickDrain(allowedSlots: number): void {
  if (!activeHandlers) {
    return;
  }
  if (activeSlots >= allowedSlots) {
    relayJsTaskWake();
    return;
  }
  void drainLoop(activeHandlers, allowedSlots);
}

function yieldToEventLoop(): Promise<void> {
  return new Promise((resolve) => {
    setImmediate(resolve);
  });
}

function dispatchTask(
  handlers: WorkerTaskHandlers,
  task: JsTask,
): Promise<unknown> {
  switch (task.type) {
    case 'Loader':
      return Promise.resolve(handlers.Loader(task));
    default: {
      const unknownType: never = task.type;
      return Promise.reject(
        new Error(
          `No JS task handler registered for type: ${String(unknownType)}`,
        ),
      );
    }
  }
}

async function drainLoop(
  handlers: WorkerTaskHandlers,
  initialAllowedSlots: number,
): Promise<void> {
  let prevId: number | undefined;
  let prevResult: unknown;
  let prevError: unknown;
  let hasPrevError = false;
  let streak = 0;
  let allowedSlots = initialAllowedSlots;

  activeSlots += 1;
  try {
    while (true) {
      const maxStreak =
        allowedSlots > 1 ? MAX_DRAIN_STREAK_DURING_REENTRY : MAX_DRAIN_STREAK;
      if (streak >= maxStreak) {
        if (prevId !== undefined) {
          completeAndTryPopJsTask(
            prevId,
            hasPrevError ? undefined : prevResult,
            hasPrevError ? prevError : undefined,
            activeSlots,
            false,
          );
          prevId = undefined;
          prevResult = undefined;
          prevError = undefined;
          hasPrevError = false;
        }
        streak = 0;
        await yieldToEventLoop();
        continue;
      }

      const next = completeAndTryPopJsTask(
        prevId,
        hasPrevError ? undefined : prevResult,
        hasPrevError ? prevError : undefined,
        activeSlots,
      );
      prevId = undefined;
      prevResult = undefined;
      prevError = undefined;
      hasPrevError = false;

      if (!next) {
        break;
      }

      allowedSlots = next.allowedSlots;
      if (activeSlots < allowedSlots) {
        queueMicrotask(() => kickDrain(allowedSlots));
      }

      streak += 1;
      try {
        prevResult = await dispatchTask(handlers, next.task);
        prevId = next.id;
      } catch (error) {
        prevError =
          error === undefined || error === null
            ? new Error(String(error))
            : error;
        hasPrevError = true;
        prevId = next.id;
      }
    }
  } finally {
    if (prevId !== undefined) {
      try {
        completeAndTryPopJsTask(
          prevId,
          hasPrevError ? undefined : prevResult,
          hasPrevError ? prevError : undefined,
          activeSlots,
          false,
        );
      } catch {
        // Ignore completion errors during worker teardown.
      }
    }
    activeSlots -= 1;
  }
}

export function subscribeWorkerTasks(
  ownerThreadId: number,
  handlers: WorkerTaskHandlers,
): void {
  activeHandlers = handlers;
  subscribeJsTasks(ownerThreadId, kickDrain, bindingHelpers);
  kickDrain(1);
}

export function getWorkerThreadData(): Partial<WorkerThreadData> | undefined {
  return (
    process as NodeJS.Process & {
      __tinypool_state__?: {
        workerData?: Partial<WorkerThreadData>;
      };
    }
  ).__tinypool_state__?.workerData;
}
