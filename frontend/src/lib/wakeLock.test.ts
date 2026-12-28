import { describe, expect, it, vi } from 'vitest';
import {
  createWakeLockManager,
  type DocumentVisibilityLike,
  type WakeLockSentinelLike,
} from './wakeLock';

function createMockEnv() {
  const visibilityListeners = new Set<() => void>();
  let visibilityState: DocumentVisibilityState = 'visible';

  const doc: DocumentVisibilityLike & {
    setVisibility(state: DocumentVisibilityState): void;
  } = {
    get visibilityState() {
      return visibilityState;
    },
    addEventListener(_type, listener) {
      visibilityListeners.add(listener);
    },
    removeEventListener(_type, listener) {
      visibilityListeners.delete(listener);
    },
    setVisibility(state) {
      visibilityState = state;
      for (const fn of visibilityListeners) {
        fn();
      }
    },
  };

  const sentinels: Array<{
    sentinel: WakeLockSentinelLike;
    triggerRelease: () => void;
    releaseSpy: ReturnType<typeof vi.fn>;
  }> = [];

  const request = vi.fn(async () => {
    const releaseListeners = new Set<() => void>();
    let released = false;
    const releaseSpy = vi.fn(async () => {
      released = true;
      for (const fn of releaseListeners) {
        fn();
      }
    });

    const sentinel: WakeLockSentinelLike = {
      get released() {
        return released;
      },
      release: releaseSpy,
      addEventListener(_type, listener) {
        releaseListeners.add(listener);
      },
      removeEventListener(_type, listener) {
        releaseListeners.delete(listener);
      },
    };

    sentinels.push({
      sentinel,
      releaseSpy,
      triggerRelease: () => {
        released = true;
        for (const fn of releaseListeners) {
          fn();
        }
      },
    });
    return sentinel;
  });

  return { doc, request, sentinels, visibilityListeners };
}

describe('createWakeLockManager', () => {
  it('safely handles unsupported environments without throwing', async () => {
    const manager = createWakeLockManager({});
    expect(manager.supported).toBe(false);
    expect(manager.isActive()).toBe(false);
    expect(await manager.enable()).toBe(false);
    expect(await manager.toggle()).toBe(false);
    await expect(manager.disable()).resolves.toBeUndefined();
  });

  it('acquires, toggles, and releases screen wake lock while notifying subscribers', async () => {
    const { doc, request, sentinels } = createMockEnv();
    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    const states: boolean[] = [];

    const unsubscribe = manager.subscribe((active) => states.push(active));
    expect(manager.supported).toBe(true);
    expect(states).toEqual([false]);

    expect(await manager.enable()).toBe(true);
    expect(request).toHaveBeenCalledWith('screen');
    expect(manager.isActive()).toBe(true);
    expect(states).toEqual([false, true]);

    expect(await manager.toggle()).toBe(false);
    expect(sentinels[0].releaseSpy).toHaveBeenCalledTimes(1);
    expect(manager.isActive()).toBe(false);
    expect(states).toEqual([false, true, false]);

    unsubscribe();
    await manager.destroy();
  });

  it('re-acquires wake lock on visibilitychange when enabled', async () => {
    const { doc, request, sentinels, visibilityListeners } = createMockEnv();
    const manager = createWakeLockManager({ wakeLock: { request }, doc });

    await manager.enable();
    expect(request).toHaveBeenCalledTimes(1);
    expect(visibilityListeners.size).toBe(1);

    // Browser automatically releases wake lock when tab hides.
    doc.setVisibility('hidden');
    sentinels[0].triggerRelease();
    expect(manager.isActive()).toBe(false);

    // Returning to visible should automatically re-acquire.
    doc.setVisibility('visible');
    await Promise.resolve();
    await Promise.resolve();

    expect(request).toHaveBeenCalledTimes(2);
    expect(manager.isActive()).toBe(true);

    await manager.destroy();
    expect(visibilityListeners.size).toBe(0);
  });

  it('reverts desired to false and detaches visibilitychange listener when initial enable fails', async () => {
    const { doc, visibilityListeners } = createMockEnv();
    const request = vi.fn(async () => {
      throw new Error('Battery saver enabled');
    });
    const manager = createWakeLockManager({ wakeLock: { request }, doc });

    expect(await manager.enable()).toBe(false);
    expect(manager.isActive()).toBe(false);
    expect(manager.isDesired()).toBe(false);
    expect(visibilityListeners.size).toBe(0);
    await manager.destroy();
  });

  it('immediately releases late sentinel when disable() is called while request() is pending', async () => {
    const { doc, visibilityListeners } = createMockEnv();
    let resolvePending!: (s: WakeLockSentinelLike) => void;
    const releaseSpy = vi.fn(async () => {});
    const lateSentinel: WakeLockSentinelLike = {
      released: false,
      release: releaseSpy,
    };
    const request = vi.fn(
      () =>
        new Promise<WakeLockSentinelLike>((resolve) => {
          resolvePending = resolve;
        }),
    );

    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    const enablePromise = manager.enable();
    expect(request).toHaveBeenCalledTimes(1);

    await manager.disable();
    expect(manager.isDesired()).toBe(false);
    expect(visibilityListeners.size).toBe(0);

    resolvePending(lateSentinel);
    expect(await enablePromise).toBe(false);
    expect(releaseSpy).toHaveBeenCalledTimes(1);
    expect(manager.isActive()).toBe(false);
    expect(manager.isDesired()).toBe(false);
  });

  it('immediately releases late sentinel when destroy() is called while request() is pending', async () => {
    const { doc, visibilityListeners } = createMockEnv();
    let resolvePending!: (s: WakeLockSentinelLike) => void;
    const releaseSpy = vi.fn(async () => {});
    const lateSentinel: WakeLockSentinelLike = {
      released: false,
      release: releaseSpy,
    };
    const request = vi.fn(
      () =>
        new Promise<WakeLockSentinelLike>((resolve) => {
          resolvePending = resolve;
        }),
    );

    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    const enablePromise = manager.enable();
    await manager.destroy();
    expect(visibilityListeners.size).toBe(0);

    resolvePending(lateSentinel);
    expect(await enablePromise).toBe(false);
    expect(releaseSpy).toHaveBeenCalledTimes(1);
    expect(manager.isActive()).toBe(false);
  });

  it('deduplicates overlapping acquire requests while one is already in flight', async () => {
    const { doc } = createMockEnv();
    let resolvePending!: (s: WakeLockSentinelLike) => void;
    const sentinel: WakeLockSentinelLike = {
      released: false,
      release: vi.fn(async () => {}),
    };
    const request = vi.fn(
      () =>
        new Promise<WakeLockSentinelLike>((resolve) => {
          resolvePending = resolve;
        }),
    );

    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    const first = manager.enable();
    const second = manager.enable();
    expect(request).toHaveBeenCalledTimes(1);

    resolvePending(sentinel);
    expect(await Promise.all([first, second])).toEqual([true, true]);
    expect(manager.isActive()).toBe(true);
    await manager.destroy();
  });

  it('defers acquisition when mounted hidden with retryOnVisibility and acquires once visible', async () => {
    const { doc, request, sentinels, visibilityListeners } = createMockEnv();
    doc.setVisibility('hidden');

    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    expect(await manager.enable({ retryOnVisibility: true })).toBe(false);
    expect(request).not.toHaveBeenCalled();
    expect(manager.isDesired()).toBe(true);
    expect(manager.isActive()).toBe(false);
    expect(visibilityListeners.size).toBe(1);

    doc.setVisibility('visible');
    await Promise.resolve();
    await Promise.resolve();

    expect(request).toHaveBeenCalledTimes(1);
    expect(manager.isActive()).toBe(true);

    await manager.destroy();
    expect(sentinels[0].releaseSpy).toHaveBeenCalledTimes(1);
    expect(visibilityListeners.size).toBe(0);
    expect(manager.isActive()).toBe(false);
  });

  it('stays silent on initial rejection with retryOnVisibility and retries when returning visible', async () => {
    const { doc, visibilityListeners } = createMockEnv();
    const releaseSpy = vi.fn(async () => {});
    let shouldFail = true;
    const request = vi.fn(async () => {
      if (shouldFail) {
        throw new Error('Low battery mode');
      }
      return {
        released: false,
        release: releaseSpy,
      } satisfies WakeLockSentinelLike;
    });

    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    expect(await manager.enable({ retryOnVisibility: true })).toBe(false);
    expect(request).toHaveBeenCalledTimes(1);
    expect(manager.isActive()).toBe(false);
    expect(manager.isDesired()).toBe(true);
    expect(visibilityListeners.size).toBe(1);

    shouldFail = false;
    doc.setVisibility('hidden');
    doc.setVisibility('visible');
    await Promise.resolve();
    await Promise.resolve();

    expect(request).toHaveBeenCalledTimes(2);
    expect(manager.isActive()).toBe(true);

    await manager.destroy();
    expect(releaseSpy).toHaveBeenCalledTimes(1);
    expect(visibilityListeners.size).toBe(0);
  });

  it('silently ignores retryOnVisibility in unsupported environments', async () => {
    const manager = createWakeLockManager({});
    expect(await manager.enable({ retryOnVisibility: true })).toBe(false);
    expect(manager.isDesired()).toBe(false);
    expect(manager.isActive()).toBe(false);
    await expect(manager.destroy()).resolves.toBeUndefined();
  });

  it('releases late sentinel and ignores later visibilitychange when destroyed during retryOnVisibility', async () => {
    const { doc, visibilityListeners } = createMockEnv();
    let resolvePending!: (s: WakeLockSentinelLike) => void;
    const releaseSpy = vi.fn(async () => {});
    const lateSentinel: WakeLockSentinelLike = {
      released: false,
      release: releaseSpy,
    };
    const request = vi.fn(
      () =>
        new Promise<WakeLockSentinelLike>((resolve) => {
          resolvePending = resolve;
        }),
    );

    const manager = createWakeLockManager({ wakeLock: { request }, doc });
    const enablePromise = manager.enable({ retryOnVisibility: true });
    expect(request).toHaveBeenCalledTimes(1);

    await manager.destroy();
    expect(manager.isDesired()).toBe(false);
    expect(visibilityListeners.size).toBe(0);

    resolvePending(lateSentinel);
    expect(await enablePromise).toBe(false);
    expect(releaseSpy).toHaveBeenCalledTimes(1);
    expect(manager.isActive()).toBe(false);

    doc.setVisibility('hidden');
    doc.setVisibility('visible');
    await Promise.resolve();
    expect(request).toHaveBeenCalledTimes(1);
  });
});
