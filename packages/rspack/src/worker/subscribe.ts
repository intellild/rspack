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

let allowedSlots = 1;
let activeSlots = 0;
let activeHandlers: WorkerTaskHandlers | undefined;

function kickDrain(): void {
  if (!activeHandlers) {
    return;
  }
  if (activeSlots >= allowedSlots) {
    relayJsTaskWake();
    return;
  }
  void drainLoop(activeHandlers);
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

async function drainLoop(handlers: WorkerTaskHandlers): Promise<void> {
  let prevId: number | undefined;
  let prevResult: unknown;
  let prevError: unknown;
  let hasPrevError = false;
  let streak = 0;

  activeSlots += 1;
  try {
    while (true) {
      if (activeSlots > allowedSlots) {
        if (prevId !== undefined) {
          completeAndTryPopJsTask(
            prevId,
            hasPrevError ? undefined : prevResult,
            hasPrevError ? prevError : undefined,
            false,
          );
          prevId = undefined;
          prevResult = undefined;
          prevError = undefined;
          hasPrevError = false;
        } else {
          relayJsTaskWake();
        }
        break;
      }

      const maxStreak =
        allowedSlots > 1 ? MAX_DRAIN_STREAK_DURING_REENTRY : MAX_DRAIN_STREAK;
      if (streak >= maxStreak) {
        if (prevId !== undefined) {
          completeAndTryPopJsTask(
            prevId,
            hasPrevError ? undefined : prevResult,
            hasPrevError ? prevError : undefined,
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
      );
      prevId = undefined;
      prevResult = undefined;
      prevError = undefined;
      hasPrevError = false;

      if (!next) {
        break;
      }

      if (activeSlots < allowedSlots) {
        queueMicrotask(kickDrain);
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
          false,
        );
      } catch {
        // Ignore completion errors during worker teardown.
      }
    }
    activeSlots -= 1;
  }
}

export function acquireWorkerReentrantSlot(): () => void {
  allowedSlots += 1;
  let released = false;
  queueMicrotask(kickDrain);
  return () => {
    if (!released) {
      released = true;
      allowedSlots -= 1;
    }
  };
}

export function subscribeWorkerTasks(
  ownerThreadId: number,
  handlers: WorkerTaskHandlers,
): void {
  activeHandlers = handlers;
  subscribeJsTasks(ownerThreadId, kickDrain, bindingHelpers);
  kickDrain();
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
