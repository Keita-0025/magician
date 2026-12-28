import { afterEach, describe, expect, it, vi } from 'vitest';
import { DEMO_RECIPES } from './demoData';
import { createStorage, type RecipeStorage } from './storage';
import { RecipeStore } from './store.svelte';
import type { Recipe, RecipeChecklistState } from './types';

function makeRealRecipe(overrides: Partial<Recipe> = {}): Recipe {
  return {
    ...DEMO_RECIPES[0],
    id: 'real-1',
    owner_id: 'owner-1',
    title: '実レシピ',
    status: 'ready',
    is_favorite: false,
    memo: '',
    created_at: '2026-12-20T00:00:00Z',
    updated_at: '2026-12-27T10:00:00Z',
    ...overrides,
  };
}

function createStructuredCloneEnforcingStorage(): RecipeStorage {
  const inner = createStorage({ forceMemory: true });
  return {
    getAllRecipes: () => inner.getAllRecipes(),
    getRecipe: (id) => inner.getRecipe(id),
    upsertRecipes: async (items) => {
      // Simulate real IndexedDB structuredClone check: throws DataCloneError on Proxies.
      structuredClone(items);
      await inner.upsertRecipes(items);
    },
    upsertRecipe: async (item) => {
      structuredClone(item);
      await inner.upsertRecipe(item);
    },
    replaceRecipes: async (items) => {
      structuredClone(items);
      await inner.replaceRecipes(items);
    },
    deleteRecipe: (id) => inner.deleteRecipe(id),
    getLastSyncedAt: () => inner.getLastSyncedAt(),
    setLastSyncedAt: (ts) => inner.setLastSyncedAt(ts),
    getChecklist: (id) => inner.getChecklist(id),
    saveChecklist: async (state) => {
      structuredClone(state);
      await inner.saveChecklist(state);
    },
    clearAll: () => inner.clearAll(),
    isUsingFallback: () => false,
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  });
}

describe('RecipeStore', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('keeps demo recipes strictly in memory and strips them completely when returning online', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const store = new RecipeStore(storage);

    // 1. First boot with API unreachable -> demo mode, nothing persisted to IndexedDB.
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Network down');
      }),
    );

    await store.init();
    expect(store.syncState).toBe('demo');
    expect(store.recipes.length).toBe(DEMO_RECIPES.length);
    expect(await storage.getAllRecipes()).toEqual([]);

    // 2. API comes back online with 1 real recipe -> demo-tomato-curry (enriching) must be purged.
    const real = makeRealRecipe({ id: 'real-1', status: 'ready' });
    const mockFetch = vi.fn(async () =>
      jsonResponse({ recipes: [real], server_time: '2026-12-27T12:00:00Z' }),
    );
    vi.stubGlobal('fetch', mockFetch);

    await store.syncWithServer({ silent: true });
    expect(store.syncState).toBe('online');
    expect(store.recipes.map((r) => r.id)).toEqual(['real-1']);
    expect(store.hasPendingRecipes).toBe(false);
    expect((await storage.getAllRecipes()).map((r) => r.id)).toEqual(['real-1']);
    // Returning from demo must perform a full fetch without updated_since.
    const calls = mockFetch.mock.calls as unknown as Array<[string]>;
    expect(calls[0][0]).toBe('/api/recipes');

    store.destroy();
  });

  it('blocks submitIngest with clear Japanese error when offline with cached real recipes', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const cached = makeRealRecipe({ id: 'real-cached' });
    await storage.upsertRecipe(cached);
    await storage.setLastSyncedAt('2026-12-27T09:00:00Z');

    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Offline');
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.syncState).toBe('offline');
    expect(store.recipes.map((r) => r.id)).toEqual(['real-cached']);

    await expect(store.submitIngest({ caption: 'テスト料理' })).rejects.toThrow(
      'オフライン中はレシピをサーバーへ送信できません。接続が戻ってから再度お試しください。',
    );
    expect(store.recipes.map((r) => r.id)).toEqual(['real-cached']);
    expect((await storage.getAllRecipes()).map((r) => r.id)).toEqual(['real-cached']);

    store.destroy();
  });

  it('reconciles server-deleted recipes on full refresh and keeps differential sync on silent poll', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const r1 = makeRealRecipe({ id: 'r1', updated_at: '2026-12-27T10:00:00Z' });
    const r2 = makeRealRecipe({ id: 'r2', updated_at: '2026-12-27T11:00:00Z' });
    const r2Updated = makeRealRecipe({
      id: 'r2',
      title: '更新後レシピ',
      updated_at: '2026-12-27T12:00:00Z',
    });

    const mockFetch = vi
      .fn()
      // Boot full sync returns r1 and r2
      .mockResolvedValueOnce(
        jsonResponse({ recipes: [r1, r2], server_time: '2026-12-27T11:30:00Z' }),
      )
      // Silent poll returns differential update for r2
      .mockResolvedValueOnce(
        jsonResponse({ recipes: [r2Updated], server_time: '2026-12-27T12:05:00Z' }),
      )
      // Manual refresh returns only r2Updated (r1 was deleted on server)
      .mockResolvedValueOnce(
        jsonResponse({ recipes: [r2Updated], server_time: '2026-12-27T12:10:00Z' }),
      );
    vi.stubGlobal('fetch', mockFetch);

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.recipes.map((r) => r.id)).toEqual(['r2', 'r1']);

    await store.syncWithServer({ silent: true });
    expect(store.recipes.find((r) => r.id === 'r2')?.title).toBe('更新後レシピ');
    expect(store.recipes.map((r) => r.id)).toEqual(['r2', 'r1']);

    await store.syncWithServer({ silent: false });
    expect(store.recipes.map((r) => r.id)).toEqual(['r2']);
    expect((await storage.getAllRecipes()).map((r) => r.id)).toEqual(['r2']);

    const urls = (mockFetch.mock.calls as unknown as Array<[string]>).map((c) => c[0]);
    expect(urls[0]).toBe('/api/recipes');
    expect(urls[1]).toContain('/api/recipes?updated_since=');
    expect(urls[2]).toBe('/api/recipes');

    store.destroy();
  });

  it('purges ghost recipes locally and from IndexedDB when fetchSingleRecipe or removeRecipe gets 404', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const r1 = makeRealRecipe({ id: 'ghost-1' });
    const r2 = makeRealRecipe({ id: 'ghost-2' });

    const mockFetch = vi.fn(async (input: string, init?: RequestInit) => {
      if (input === '/api/recipes' && init?.method === 'GET') {
        return jsonResponse({ recipes: [r1, r2], server_time: '2026-12-27T12:00:00Z' });
      }
      if (input === '/api/recipes/ghost-1' && init?.method === 'GET') {
        return new Response('not found', { status: 404 });
      }
      if (input === '/api/recipes/ghost-2' && init?.method === 'DELETE') {
        return new Response('not found', { status: 404 });
      }
      return jsonResponse({}, 500);
    });
    vi.stubGlobal('fetch', mockFetch);

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.recipes.map((r) => r.id).sort()).toEqual(['ghost-1', 'ghost-2']);

    // Navigating to ghost-1 triggers fetchSingleRecipe -> 404 -> purged
    store.navigateToRecipe('ghost-1');
    await vi.waitFor(() => {
      expect(store.recipes.some((r) => r.id === 'ghost-1')).toBe(false);
    });
    expect(await storage.getRecipe('ghost-1')).toBeNull();

    // Deleting ghost-2 receives 404 -> still treated as deleted and purged
    await store.removeRecipe('ghost-2');
    expect(store.recipes).toEqual([]);
    expect(await storage.getRecipe('ghost-2')).toBeNull();

    store.destroy();
  });

  it('passes plain objects (never Svelte proxies) to storage on toggleFavorite, saveMemo, and checklist updates', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const r1 = makeRealRecipe({ id: 'r-proxy-check', is_favorite: false, memo: '' });

    let currentRecipe = r1;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes') {
          return jsonResponse({ recipes: [currentRecipe], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/r-proxy-check' && init?.method === 'GET') {
          return jsonResponse(currentRecipe);
        }
        if (input === '/api/recipes/r-proxy-check' && init?.method === 'PATCH') {
          const patch = JSON.parse(String(init.body));
          currentRecipe = { ...currentRecipe, ...patch, updated_at: '2026-12-27T12:05:00Z' };
          return jsonResponse(currentRecipe);
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    store.navigateToRecipe('r-proxy-check');

    await expect(store.toggleFavorite('r-proxy-check')).resolves.toBeUndefined();
    expect(store.recipes[0].is_favorite).toBe(true);

    await expect(store.saveMemo('r-proxy-check', '塩を少し控えめに')).resolves.toBe(true);
    expect(store.recipes[0].memo).toBe('塩を少し控えめに');

    await expect(store.toggleIngredientCheck('r-proxy-check', 0)).resolves.toBeUndefined();
    expect((await storage.getChecklist('r-proxy-check')).checkedIngredients).toEqual([0]);

    store.destroy();
  });

  it('guards against stale async checklist and detail responses during rapid navigation', async () => {
    const resolvers = new Map<string, (state: RecipeChecklistState) => void>();
    const inner = createStorage({ forceMemory: true });
    const delayedStorage: RecipeStorage = {
      ...inner,
      getChecklist: (recipeId) =>
        new Promise<RecipeChecklistState>((resolve) => {
          resolvers.set(recipeId, resolve);
        }),
    };

    const detailResolvers = new Map<string, (res: Response) => void>();
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string) => {
        if (input === '/api/recipes') {
          return Promise.resolve(
            jsonResponse({ recipes: [], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        return new Promise<Response>((resolve) => {
          detailResolvers.set(input, resolve);
        });
      }),
    );

    const store = new RecipeStore(delayedStorage);
    await store.init();

    // Rapidly navigate to A, then immediately to B before A resolves.
    store.navigateToRecipe('rec-a');
    store.navigateToRecipe('rec-b');
    expect(store.loadingDetail).toBe(true);

    // Resolve stale checklist A first -> must be ignored.
    resolvers.get('rec-a')?.({ recipeId: 'rec-a', checkedIngredients: [0], completedSteps: [1] });
    await Promise.resolve();
    expect(store.checklist.recipeId).not.toBe('rec-a');

    // Resolve stale detail A -> loadingDetail must remain true for B.
    detailResolvers.get('/api/recipes/rec-a')?.(
      jsonResponse(makeRealRecipe({ id: 'rec-a' })),
    );
    await Promise.resolve();
    await Promise.resolve();
    expect(store.loadingDetail).toBe(true);

    // Resolve current checklist B and detail B -> updates cleanly.
    resolvers.get('rec-b')?.({ recipeId: 'rec-b', checkedIngredients: [2], completedSteps: [] });
    detailResolvers.get('/api/recipes/rec-b')?.(
      jsonResponse(makeRealRecipe({ id: 'rec-b' })),
    );
    await vi.waitFor(() => {
      expect(store.loadingDetail).toBe(false);
    });
    expect(store.checklist).toEqual({
      recipeId: 'rec-b',
      checkedIngredients: [2],
      completedSteps: [],
    });

    store.destroy();
  });

  it('optimistically updates recipe, persists to IndexedDB, renumbers steps, and syncs cover_image set and null clear', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'edit-1',
      title: '元のタイトル',
      summary: '元の概要',
      servings: 2,
      cook_time_minutes: 15,
      tags: ['定番'],
      cover_image: null,
      updated_at: '2026-12-27T10:00:00Z',
    });

    let resolvePatch!: (res: Response) => void;
    const patchBodies: Array<Record<string, unknown>> = [];
    const mockFetch = vi.fn((input: string, init?: RequestInit) => {
      if (input === '/api/recipes' && init?.method === 'GET') {
        return Promise.resolve(
          jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' }),
        );
      }
      if (input === '/api/recipes/edit-1' && init?.method === 'PATCH') {
        const body = JSON.parse(String(init.body)) as Record<string, unknown>;
        patchBodies.push(body);
        if (patchBodies.length === 1) {
          return new Promise<Response>((resolve) => {
            resolvePatch = resolve;
          });
        }
        return Promise.resolve(
          jsonResponse({
            ...initial,
            ...patchBodies[0],
            ...body,
            updated_at: '2026-12-27T12:10:00Z',
          }),
        );
      }
      return Promise.resolve(jsonResponse({}, 404));
    });
    vi.stubGlobal('fetch', mockFetch);

    const store = new RecipeStore(storage);
    await store.init();

    const coverDataUrl = 'data:image/webp;base64,UklGRh4AAABXRUJQ';
    const updatePromise = store.updateRecipe('edit-1', {
      title: '  改訂照り焼きチキン  ',
      summary: '  外パリ中ジューシー  ',
      servings: 4,
      cook_time_minutes: 20,
      tags: [' 鶏肉 ', '定番', '鶏肉', '  '],
      ingredients: [
        { name: ' 鶏もも肉 ', amount: 400, unit: ' g ', note: '  一口大 ', group: ' メイン ' },
        { name: '   ', amount: 1, unit: '大さじ', note: null, group: null },
      ],
      steps: [
        { order: 9, instruction: '  下味をつける  ', tip: '  しっかり揉み込む  ' },
        { order: 2, instruction: '   ', tip: '無視される' },
        { order: 5, instruction: '皮目から焼く', tip: '   ' },
      ],
      cover_image: coverDataUrl,
    });

    // Optimistic update applied immediately before PATCH resolves
    expect(store.recipes[0].title).toBe('改訂照り焼きチキン');
    expect(store.recipes[0].tags).toEqual(['鶏肉', '定番']);
    expect(store.recipes[0].ingredients).toEqual([
      { name: '鶏もも肉', amount: 400, unit: 'g', note: '一口大', group: 'メイン' },
    ]);
    expect(store.recipes[0].steps).toEqual([
      { order: 1, instruction: '下味をつける', tip: 'しっかり揉み込む' },
      { order: 2, instruction: '皮目から焼く', tip: null },
    ]);
    expect(store.recipes[0].cover_image).toBe(coverDataUrl);

    await vi.waitFor(async () => {
      expect((await storage.getRecipe('edit-1'))?.title).toBe('改訂照り焼きチキン');
    });

    // Resolve server PATCH
    resolvePatch(
      jsonResponse({
        ...initial,
        ...patchBodies[0],
        updated_at: '2026-12-27T12:05:00Z',
      }),
    );

    await expect(updatePromise).resolves.toBe(true);
    expect(store.toastMessage).toBe('レシピを保存しました');
    expect(store.recipes[0].updated_at).toBe('2026-12-27T12:05:00Z');
    expect((await storage.getRecipe('edit-1'))?.cover_image).toBe(coverDataUrl);

    // Clear cover_image with explicit null
    await expect(store.updateRecipe('edit-1', { cover_image: null })).resolves.toBe(true);
    expect(patchBodies[1]).toEqual({ cover_image: null });
    expect(store.recipes[0].cover_image).toBeNull();
    expect((await storage.getRecipe('edit-1'))?.cover_image).toBeNull();

    // Minimal invariants rejected without mutating state
    await expect(store.updateRecipe('edit-1', { title: '   ' })).resolves.toBe(false);
    await expect(store.updateRecipe('edit-1', { servings: 0 })).resolves.toBe(false);
    await expect(
      store.updateRecipe('edit-1', { cover_image: 'javascript:alert(1)' }),
    ).resolves.toBe(false);
    await expect(store.updateRecipe('non-existent', { title: 'x' })).resolves.toBe(false);

    store.destroy();
  });

  it('rolls back reactive state and IndexedDB with toast when PATCH fails or when offline', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'rollback-1',
      title: '元のレシピ',
      cover_image: 'https://cdn.example.com/original.webp',
      updated_at: '2026-12-27T10:00:00Z',
    });

    // 1. Server PATCH returns 500 -> rollback both state and IndexedDB
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/rollback-1' && init?.method === 'PATCH') {
          return new Response('internal error', { status: 500 });
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    const ok = await store.updateRecipe('rollback-1', {
      title: '失敗する更新',
      cover_image: null,
    });
    expect(ok).toBe(false);
    expect(store.toastMessage).toBe('レシピの保存に失敗しました');
    expect(store.recipes[0].title).toBe('元のレシピ');
    expect(store.recipes[0].cover_image).toBe('https://cdn.example.com/original.webp');
    expect(store.recipes[0].updated_at).toBe('2026-12-27T10:00:00Z');
    const persistedAfterFail = await storage.getRecipe('rollback-1');
    expect(persistedAfterFail?.title).toBe('元のレシピ');
    expect(persistedAfterFail?.cover_image).toBe('https://cdn.example.com/original.webp');
    store.destroy();

    // 2. Offline mode -> rejects immediately without writing to IndexedDB
    const offlineStorage = createStructuredCloneEnforcingStorage();
    await offlineStorage.upsertRecipe(initial);
    const upsertSpy = vi.spyOn(offlineStorage, 'upsertRecipe');
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Offline');
      }),
    );
    const offlineStore = new RecipeStore(offlineStorage);
    await offlineStore.init();
    expect(offlineStore.syncState).toBe('offline');

    const offlineOk = await offlineStore.updateRecipe('rollback-1', {
      title: 'オフライン更新',
      cover_image: null,
    });
    expect(offlineOk).toBe(false);
    expect(upsertSpy).not.toHaveBeenCalled();
    expect(offlineStore.toastMessage).toBe('オフラインのためレシピを保存できませんでした');
    expect(offlineStore.recipes[0].title).toBe('元のレシピ');
    expect(offlineStore.recipes[0].cover_image).toBe('https://cdn.example.com/original.webp');
    expect((await offlineStorage.getRecipe('rollback-1'))?.title).toBe('元のレシピ');
    expect((await offlineStorage.getRecipe('rollback-1'))?.cover_image).toBe(
      'https://cdn.example.com/original.webp',
    );
    offlineStore.destroy();
  });

  it('updates demo recipes in memory without persisting to IndexedDB', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Offline');
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.syncState).toBe('demo');

    const demoId = DEMO_RECIPES[0].id;
    const coverDataUrl = 'data:image/jpeg;base64,/9j/4AAQSkZJRg==';
    const ok = await store.updateRecipe(demoId, {
      title: 'デモ編集レシピ',
      cover_image: coverDataUrl,
    });

    expect(ok).toBe(true);
    expect(store.toastMessage).toBe('レシピを保存しました（デモ）');
    const updated = store.recipes.find((r) => r.id === demoId);
    expect(updated?.title).toBe('デモ編集レシピ');
    expect(updated?.cover_image).toBe(coverDataUrl);
    expect(await storage.getAllRecipes()).toEqual([]);

    store.destroy();
  });

  it('prevents a slow failing updateRecipe from overwriting newer toggleFavorite, second updateRecipe, or syncWithServer updates', async () => {
    // 1. Slow failing updateRecipe vs newer toggleFavorite
    {
      const storage = createStructuredCloneEnforcingStorage();
      const initial = makeRealRecipe({ id: 'race-fav', title: '元タイトル', is_favorite: false });
      let resolveFirstPatch!: (res: Response) => void;
      let patchCall = 0;

      vi.stubGlobal(
        'fetch',
        vi.fn((input: string, init?: RequestInit) => {
          if (input === '/api/recipes' && init?.method === 'GET') {
            return Promise.resolve(
              jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' }),
            );
          }
          if (input === '/api/recipes/race-fav' && init?.method === 'PATCH') {
            patchCall += 1;
            if (patchCall === 1) {
              return new Promise<Response>((resolve) => {
                resolveFirstPatch = resolve;
              });
            }
            const patch = JSON.parse(String(init.body)) as Record<string, unknown>;
            return Promise.resolve(
              jsonResponse({
                ...initial,
                ...patch,
                updated_at: '2026-12-27T12:05:00Z',
              }),
            );
          }
          return Promise.resolve(jsonResponse({}, 404));
        }),
      );

      const store = new RecipeStore(storage);
      await store.init();

      const slowUpdate = store.updateRecipe('race-fav', { title: '遅い失敗更新' });
      await store.toggleFavorite('race-fav');
      expect(store.recipes[0].is_favorite).toBe(true);

      resolveFirstPatch(new Response('server error', { status: 500 }));
      await expect(slowUpdate).resolves.toBe(false);
      expect(store.toastMessage).toBe('レシピの保存に失敗しました');
      expect(store.recipes[0].is_favorite).toBe(true);
      expect((await storage.getRecipe('race-fav'))?.is_favorite).toBe(true);
      store.destroy();
    }

    // 2. Slow failing updateRecipe vs newer succeeding updateRecipe
    {
      const storage = createStructuredCloneEnforcingStorage();
      const initial = makeRealRecipe({ id: 'race-upd', title: 'v0' });
      let resolveFirstPatch!: (res: Response) => void;
      let patchCall = 0;

      vi.stubGlobal(
        'fetch',
        vi.fn((input: string, init?: RequestInit) => {
          if (input === '/api/recipes' && init?.method === 'GET') {
            return Promise.resolve(
              jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' }),
            );
          }
          if (input === '/api/recipes/race-upd' && init?.method === 'PATCH') {
            patchCall += 1;
            if (patchCall === 1) {
              return new Promise<Response>((resolve) => {
                resolveFirstPatch = resolve;
              });
            }
            const patch = JSON.parse(String(init.body)) as Record<string, unknown>;
            return Promise.resolve(
              jsonResponse({
                ...initial,
                ...patch,
                updated_at: '2026-12-27T12:06:00Z',
              }),
            );
          }
          return Promise.resolve(jsonResponse({}, 404));
        }),
      );

      const store = new RecipeStore(storage);
      await store.init();

      const slowUpdate = store.updateRecipe('race-upd', { title: 'v1-slow-fail' });
      await expect(store.updateRecipe('race-upd', { title: 'v2-winner' })).resolves.toBe(true);
      expect(store.recipes[0].title).toBe('v2-winner');

      resolveFirstPatch(new Response('server error', { status: 500 }));
      await expect(slowUpdate).resolves.toBe(false);
      expect(store.recipes[0].title).toBe('v2-winner');
      expect((await storage.getRecipe('race-upd'))?.title).toBe('v2-winner');
      store.destroy();
    }

    // 3. Slow failing updateRecipe vs newer syncWithServer update
    {
      const storage = createStructuredCloneEnforcingStorage();
      const initial = makeRealRecipe({ id: 'race-sync', title: 'ローカル旧版' });
      const synced = makeRealRecipe({
        id: 'race-sync',
        title: 'サーバー最新版',
        updated_at: '2026-12-27T12:10:00Z',
      });
      let resolveSlowPatch!: (res: Response) => void;
      let getCall = 0;

      vi.stubGlobal(
        'fetch',
        vi.fn((input: string, init?: RequestInit) => {
          if (input.startsWith('/api/recipes') && init?.method === 'GET') {
            getCall += 1;
            const list = getCall === 1 ? [initial] : [synced];
            return Promise.resolve(
              jsonResponse({ recipes: list, server_time: '2026-12-27T12:10:00Z' }),
            );
          }
          if (input === '/api/recipes/race-sync' && init?.method === 'PATCH') {
            return new Promise<Response>((resolve) => {
              resolveSlowPatch = resolve;
            });
          }
          return Promise.resolve(jsonResponse({}, 404));
        }),
      );

      const store = new RecipeStore(storage);
      await store.init();

      const slowUpdate = store.updateRecipe('race-sync', { title: '失敗する編集' });
      await store.syncWithServer({ silent: false });
      expect(store.recipes[0].title).toBe('サーバー最新版');

      resolveSlowPatch(new Response('server error', { status: 500 }));
      await expect(slowUpdate).resolves.toBe(false);
      expect(store.recipes[0].title).toBe('サーバー最新版');
      expect((await storage.getRecipe('race-sync'))?.title).toBe('サーバー最新版');
      store.destroy();
    }
  });

  it('removes ghost recipe from state and IndexedDB instead of reviving when PATCH returns 404', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({ id: 'deleted-on-server', title: '削除済み予定' });

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/deleted-on-server' && init?.method === 'PATCH') {
          return new Response('not found', { status: 404 });
        }
        return jsonResponse({}, 500);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.recipes.map((r) => r.id)).toEqual(['deleted-on-server']);

    const ok = await store.updateRecipe('deleted-on-server', { title: '編集しようとした' });
    expect(ok).toBe(false);
    expect(store.toastMessage).toBe('このレシピはすでに削除されています');
    expect(store.recipes).toEqual([]);
    expect(await storage.getRecipe('deleted-on-server')).toBeNull();

    store.destroy();
  });

  it('rejects negative ingredient amounts and non-integer or out-of-range cook_time_minutes cleanly', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({ id: 'validate-1', title: '検証用レシピ', cook_time_minutes: 10 });
    const mockFetch = vi.fn(async (input: string, init?: RequestInit) => {
      if (input === '/api/recipes' && init?.method === 'GET') {
        return jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' });
      }
      return jsonResponse({}, 500);
    });
    vi.stubGlobal('fetch', mockFetch);

    const store = new RecipeStore(storage);
    await store.init();
    const fetchCallsAfterInit = mockFetch.mock.calls.length;

    await expect(
      store.updateRecipe('validate-1', {
        ingredients: [{ name: '塩', amount: -1, unit: 'g', note: null, group: null }],
      }),
    ).resolves.toBe(false);
    await expect(
      store.updateRecipe('validate-1', {
        ingredients: [{ name: '塩', amount: Number.NaN, unit: 'g', note: null, group: null }],
      }),
    ).resolves.toBe(false);
    await expect(store.updateRecipe('validate-1', { cook_time_minutes: 12.5 })).resolves.toBe(false);
    await expect(store.updateRecipe('validate-1', { cook_time_minutes: -1 })).resolves.toBe(false);
    await expect(
      store.updateRecipe('validate-1', { cook_time_minutes: 2_147_483_648 }),
    ).resolves.toBe(false);
    await expect(store.updateRecipe('validate-1', { servings: Number.NaN })).resolves.toBe(false);
    await expect(store.updateRecipe('validate-1', { servings: -2 })).resolves.toBe(false);

    expect(mockFetch.mock.calls.length).toBe(fetchCallsAfterInit);
    expect(store.recipes[0].cook_time_minutes).toBe(10);

    store.destroy();
  });
});
