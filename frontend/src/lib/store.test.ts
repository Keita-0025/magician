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

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes') {
          return jsonResponse({ recipes: [r1], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/r-proxy-check' && init?.method === 'PATCH') {
          const patch = JSON.parse(String(init.body));
          return jsonResponse({ ...r1, ...patch, updated_at: '2026-12-27T12:05:00Z' });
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
});
