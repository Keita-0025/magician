export interface WakeLockSentinelLike {
  readonly released?: boolean;
  release(): Promise<void>;
  addEventListener?(type: 'release', listener: () => void): void;
  removeEventListener?(type: 'release', listener: () => void): void;
}

export interface WakeLockApiLike {
  request(type: 'screen'): Promise<WakeLockSentinelLike>;
}

export interface DocumentVisibilityLike {
  readonly visibilityState: DocumentVisibilityState;
  addEventListener(type: 'visibilitychange', listener: () => void): void;
  removeEventListener(type: 'visibilitychange', listener: () => void): void;
}

export interface WakeLockEnv {
  wakeLock?: WakeLockApiLike;
  doc?: DocumentVisibilityLike;
}

export interface WakeLockEnableOptions {
  retryOnVisibility?: boolean;
}

export interface WakeLockController {
  readonly supported: boolean;
  isActive(): boolean;
  isDesired(): boolean;
  enable(options?: WakeLockEnableOptions): Promise<boolean>;
  disable(): Promise<void>;
  toggle(): Promise<boolean>;
  subscribe(listener: (active: boolean) => void): () => void;
  destroy(): Promise<void>;
}

function getDefaultEnv(): WakeLockEnv {
  const nav = typeof navigator !== 'undefined' ? navigator : undefined;
  const doc = typeof document !== 'undefined' ? document : undefined;
  const wakeLock = nav && 'wakeLock' in nav ? (nav.wakeLock as WakeLockApiLike) : undefined;
  return { wakeLock, doc };
}

export function createWakeLockManager(customEnv?: WakeLockEnv): WakeLockController {
  const env = customEnv ?? getDefaultEnv();
  const supported = Boolean(env.wakeLock && typeof env.wakeLock.request === 'function');
  const listeners = new Set<(active: boolean) => void>();

  let sentinel: WakeLockSentinelLike | null = null;
  let desired = false;
  let active = false;
  let listeningVisibility = false;
  let acquiringPromise: Promise<boolean> | null = null;

  function notify(nextActive: boolean): void {
    if (active === nextActive) {
      return;
    }
    active = nextActive;
    for (const listener of listeners) {
      listener(active);
    }
  }

  const handleRelease = (): void => {
    sentinel = null;
    notify(false);
  };

  async function releaseSentinel(target: WakeLockSentinelLike | null): Promise<void> {
    if (!target) {
      return;
    }
    target.removeEventListener?.('release', handleRelease);
    try {
      await target.release();
    } catch {
      // Ignore release errors from already-released sentinels.
    }
  }

  async function acquire(): Promise<boolean> {
    if (!supported || !env.wakeLock || !desired) {
      return false;
    }
    if (sentinel && !sentinel.released) {
      notify(true);
      return true;
    }
    if (acquiringPromise) {
      return acquiringPromise;
    }

    const promise = (async () => {
      try {
        const nextSentinel = await env.wakeLock!.request('screen');
        if (!desired) {
          await releaseSentinel(nextSentinel);
          notify(false);
          return false;
        }
        if (sentinel && sentinel !== nextSentinel) {
          const prev = sentinel;
          sentinel = null;
          await releaseSentinel(prev);
        }
        sentinel = nextSentinel;
        sentinel.addEventListener?.('release', handleRelease);
        notify(true);
        return true;
      } catch {
        sentinel = null;
        notify(false);
        return false;
      }
    })();

    acquiringPromise = promise;
    void promise.finally(() => {
      if (acquiringPromise === promise) {
        acquiringPromise = null;
      }
    });
    return promise;
  }

  const handleVisibilityChange = (): void => {
    if (!desired || !env.doc) {
      return;
    }
    if (env.doc.visibilityState === 'visible') {
      void acquire();
    }
  };

  function ensureVisibilityListener(): void {
    if (listeningVisibility || !env.doc) {
      return;
    }
    env.doc.addEventListener('visibilitychange', handleVisibilityChange);
    listeningVisibility = true;
  }

  function removeVisibilityListener(): void {
    if (!listeningVisibility || !env.doc) {
      return;
    }
    env.doc.removeEventListener('visibilitychange', handleVisibilityChange);
    listeningVisibility = false;
  }

  async function disable(): Promise<void> {
    desired = false;
    removeVisibilityListener();
    const current = sentinel;
    sentinel = null;
    await releaseSentinel(current);
    notify(false);
  }

  async function enable(options?: WakeLockEnableOptions): Promise<boolean> {
    const retryOnVisibility = Boolean(options?.retryOnVisibility);
    if (!supported) {
      desired = false;
      removeVisibilityListener();
      notify(false);
      return false;
    }
    desired = true;
    ensureVisibilityListener();
    if (retryOnVisibility && env.doc && env.doc.visibilityState !== 'visible') {
      notify(false);
      return false;
    }
    const ok = await acquire();
    if (!ok && !retryOnVisibility) {
      desired = false;
      removeVisibilityListener();
      notify(false);
    }
    return ok;
  }

  return {
    supported,
    isActive: () => active,
    isDesired: () => desired,
    enable,
    disable,
    async toggle() {
      if (desired || active) {
        await disable();
        return false;
      }
      return enable();
    },
    subscribe(listener) {
      listeners.add(listener);
      listener(active);
      return () => {
        listeners.delete(listener);
      };
    },
    async destroy() {
      await disable();
      listeners.clear();
    },
  };
}
