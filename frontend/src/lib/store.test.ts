import { afterEach, describe, expect, it, vi } from 'vitest';
import { SESSION_TOKEN_STORAGE_KEY, getSessionToken, setSessionToken } from './api';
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

    let recipeFetchCount = 0;
    const mockFetch = vi.fn(async (input: string) => {
      if (input === '/api/auth/status') {
        return jsonResponse({ auth_required: false, authenticated: true });
      }
      recipeFetchCount += 1;
      if (recipeFetchCount === 1) {
        return jsonResponse({ recipes: [r1, r2], server_time: '2026-12-27T11:30:00Z' });
      }
      if (recipeFetchCount === 2) {
        return jsonResponse({ recipes: [r2Updated], server_time: '2026-12-27T12:05:00Z' });
      }
      return jsonResponse({ recipes: [r2Updated], server_time: '2026-12-27T12:10:00Z' });
    });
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

    const recipeUrls = (mockFetch.mock.calls as unknown as Array<[string]>)
      .map((c) => c[0])
      .filter((u) => u.startsWith('/api/recipes'));
    expect(recipeUrls[0]).toBe('/api/recipes');
    expect(recipeUrls[1]).toContain('/api/recipes?updated_since=');
    expect(recipeUrls[2]).toBe('/api/recipes');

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
        if (input === '/api/auth/status') {
          return Promise.resolve(jsonResponse({ auth_required: false, authenticated: true }));
        }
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

  it('optimistically updates recipe in memory and IndexedDB, then reconciles with PATCH response', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'edit-1',
      title: '元のタイトル',
      cover_image: null,
    });

    let resolvePatch: ((res: Response) => void) | null = null;
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input === '/api/recipes/edit-1' && init?.method === 'PATCH') {
          return new Promise<Response>((resolve) => {
            resolvePatch = resolve;
          });
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    const cover = 'data:image/jpeg;base64,AAAA';
    const updatePromise = store.updateRecipe('edit-1', {
      title: '  更新後タイトル  ',
      servings: 3,
      cook_time_minutes: null,
      cover_image: cover,
      steps: [
        { order: 9, instruction: '手順1', tip: null },
        { order: 2, instruction: '   ', tip: null },
        { order: 5, instruction: '手順2', tip: '弱火で' },
      ],
    });

    // Optimistic state is visible immediately before server responds.
    expect(store.recipes[0].title).toBe('更新後タイトル');
    expect(store.recipes[0].cover_image).toBe(cover);
    expect(store.recipes[0].steps).toEqual([
      { order: 1, instruction: '手順1', tip: null },
      { order: 2, instruction: '手順2', tip: '弱火で' },
    ]);
    await vi.waitFor(async () => {
      expect((await storage.getRecipe('edit-1'))?.title).toBe('更新後タイトル');
    });

    resolvePatch!(
      jsonResponse({
        ...initial,
        title: '更新後タイトル',
        servings: 3,
        cook_time_minutes: null,
        cover_image: cover,
        steps: [
          { order: 1, instruction: '手順1', tip: null },
          { order: 2, instruction: '手順2', tip: '弱火で' },
        ],
        updated_at: '2026-12-27T12:10:00Z',
      }),
    );

    const saved = await updatePromise;
    expect(saved.updated_at).toBe('2026-12-27T12:10:00Z');
    expect(store.recipes[0].cover_image).toBe(cover);
    expect((await storage.getRecipe('edit-1'))?.cover_image).toBe(cover);

    store.destroy();
  });

  it('rolls back memory and IndexedDB and notifies user when PATCH fails', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'edit-fail',
      title: '元のレシピ名',
      cover_image: 'https://example.com/original.jpg',
    });

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/edit-fail' && init?.method === 'PATCH') {
          return new Response('validation failed', { status: 400 });
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    await expect(
      store.updateRecipe('edit-fail', {
        title: '失敗する変更',
        cover_image: null,
      }),
    ).rejects.toThrow();

    expect(store.recipes[0].title).toBe('元のレシピ名');
    expect(store.recipes[0].cover_image).toBe('https://example.com/original.jpg');
    const persisted = await storage.getRecipe('edit-fail');
    expect(persisted?.title).toBe('元のレシピ名');
    expect(persisted?.cover_image).toBe('https://example.com/original.jpg');
    expect(store.toastMessage).toBe('レシピの保存に失敗しました');

    store.destroy();
  });

  it('applies updateRecipe locally without writing to IndexedDB in demo mode and rejects pending status', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('offline');
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.syncState).toBe('demo');

    const pendingDemo = store.recipes.find((r) => r.status === 'enriching')!;
    await expect(
      store.updateRecipe(pendingDemo.id, { title: '解析中は編集不可' }),
    ).rejects.toThrow('AI解析中のため保存できません');

    const targetId = store.recipes.find((r) => r.status === 'ready')!.id;
    const updated = await store.updateRecipe(targetId, {
      title: 'デモ編集済みタイトル',
      cover_image: 'data:image/jpeg;base64,AAAA',
    });

    expect(updated.title).toBe('デモ編集済みタイトル');
    expect(store.recipes.find((r) => r.id === targetId)?.cover_image).toBe(
      'data:image/jpeg;base64,AAAA',
    );
    expect(await storage.getAllRecipes()).toEqual([]);

    store.destroy();
  });

  it('rejects invalid cover_image, overflow cook_time_minutes, and pending statuses before mutating state', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({ id: 'val-1', cover_image: null });
    const processing = makeRealRecipe({ id: 'proc-1', status: 'processing' });
    const enriching = makeRealRecipe({ id: 'enr-1', status: 'enriching' });
    const mockFetch = vi.fn(async (input: string) => {
      if (input === '/api/auth/status') {
        return jsonResponse({ auth_required: false, authenticated: true });
      }
      if (input === '/api/recipes') {
        return jsonResponse({
          recipes: [initial, processing, enriching],
          server_time: '2026-12-27T12:00:00Z',
        });
      }
      return jsonResponse({}, 500);
    });
    vi.stubGlobal('fetch', mockFetch);

    const store = new RecipeStore(storage);
    await store.init();

    await expect(
      store.updateRecipe('val-1', { cover_image: 'data:image/svg+xml;base64,PHN2Zz4=' }),
    ).rejects.toThrow('カバー写真の形式またはサイズが不正です');
    await expect(
      store.updateRecipe('val-1', { cook_time_minutes: 2_147_483_648 }),
    ).rejects.toThrow('調理時間は0以上の有効な整数（分）で入力してください');
    await expect(store.updateRecipe('proc-1', { title: '変更' })).rejects.toThrow(
      'AI解析中のため保存できません',
    );
    await expect(store.updateRecipe('enr-1', { title: '変更' })).rejects.toThrow(
      'AI解析中のため保存できません',
    );
    const recipeCalls = (mockFetch.mock.calls as unknown as Array<[string]>).filter((c) =>
      c[0].startsWith('/api/recipes'),
    );
    expect(recipeCalls).toHaveLength(1);

    store.destroy();
  });

  it('preserves checklists on title/cover edits even when identical ingredients/steps are passed, and resets only when content actually changes (Major 2)', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'chk-1',
      title: '初期料理',
      cover_image: null,
    });

    let currentRecipe = initial;
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [currentRecipe], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/chk-1' && init?.method === 'GET') {
          return jsonResponse(currentRecipe);
        }
        if (input === '/api/recipes/chk-1' && init?.method === 'PATCH') {
          const patch = JSON.parse(String(init.body)) as Record<string, unknown>;
          currentRecipe = { ...currentRecipe, ...patch, updated_at: '2026-12-27T12:05:00Z' };
          return jsonResponse(currentRecipe);
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    store.navigateToRecipe('chk-1');
    await store.toggleIngredientCheck('chk-1', 0);
    await store.toggleIngredientCheck('chk-1', 2);
    await store.toggleStepComplete('chk-1', 1);

    // 1. Update title & cover_image while passing identical ingredients and steps -> checklists stay intact.
    await store.updateRecipe('chk-1', {
      title: '写真とタイトルだけ変更',
      cover_image: 'data:image/jpeg;base64,AAAA',
      ingredients: initial.ingredients.map((item) => ({ ...item, name: ` ${item.name} ` })),
      steps: initial.steps.map((step) => ({ ...step })),
    });
    expect(store.checklist.checkedIngredients).toEqual([0, 2]);
    expect(store.checklist.completedSteps).toEqual([1]);

    // 2. Actually edit ingredients -> only ingredient checks reset, step checks remain.
    await store.updateRecipe('chk-1', {
      ingredients: [...initial.ingredients, { name: 'ねぎ', amount: 1, unit: '本', note: null, group: null }],
    });
    expect(store.checklist.checkedIngredients).toEqual([]);
    expect(store.checklist.completedSteps).toEqual([1]);

    // 3. Re-check an ingredient and actually edit steps -> only step checks reset.
    await store.toggleIngredientCheck('chk-1', 0);
    await store.updateRecipe('chk-1', {
      steps: [{ order: 1, instruction: '完全に新しい手順', tip: null }],
    });
    expect(store.checklist.checkedIngredients).toEqual([0]);
    expect(store.checklist.completedSteps).toEqual([]);

    store.destroy();
  });

  it('prevents stale fetchSingleRecipe and syncWithServer responses from rolling back edits or resurrecting deleted recipes (Major 3)', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const rEdit = makeRealRecipe({ id: 'race-edit', title: '編集前タイトル', updated_at: '2026-12-27T10:00:00Z' });
    const rDelete = makeRealRecipe({ id: 'race-del', title: '削除予定レシピ', updated_at: '2026-12-27T10:01:00Z' });
    const rOther = makeRealRecipe({ id: 'race-other', title: '他端末更新前', updated_at: '2026-12-27T10:02:00Z' });

    let resolveDetailEdit: ((res: Response) => void) | null = null;
    let resolveDetailDel: ((res: Response) => void) | null = null;
    let resolveDiffSync: ((res: Response) => void) | null = null;
    let resolveFullSync: ((res: Response) => void) | null = null;
    let resolveInflightPatch: ((res: Response) => void) | null = null;
    let listCallCount = 0;
    let patchEditCount = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          listCallCount += 1;
          if (listCallCount === 1) {
            return Promise.resolve(
              jsonResponse({
                recipes: [rEdit, rDelete, rOther],
                server_time: '2026-12-27T12:00:00Z',
              }),
            );
          }
          return new Promise<Response>((resolve) => {
            resolveFullSync = resolve;
          });
        }
        if (input.startsWith('/api/recipes?updated_since=') && init?.method === 'GET') {
          return new Promise<Response>((resolve) => {
            resolveDiffSync = resolve;
          });
        }
        if (input === '/api/recipes/race-edit' && init?.method === 'GET') {
          return new Promise<Response>((resolve) => {
            resolveDetailEdit = resolve;
          });
        }
        if (input === '/api/recipes/race-del' && init?.method === 'GET') {
          return new Promise<Response>((resolve) => {
            resolveDetailDel = resolve;
          });
        }
        if (input === '/api/recipes/race-edit' && init?.method === 'PATCH') {
          patchEditCount += 1;
          const patch = JSON.parse(String(init.body)) as Record<string, unknown>;
          if (patchEditCount === 3) {
            return new Promise<Response>((resolve) => {
              resolveInflightPatch = resolve;
            });
          }
          return Promise.resolve(
            jsonResponse({ ...rEdit, ...patch, updated_at: '2026-12-27T12:10:00Z' }),
          );
        }
        if (input === '/api/recipes/race-del' && init?.method === 'DELETE') {
          return Promise.resolve(new Response(null, { status: 204 }));
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // 1. Start detail GET for race-edit, then complete updateRecipe before GET resolves.
    store.navigateToRecipe('race-edit');
    await store.updateRecipe('race-edit', { title: '保存済みタイトル' });
    resolveDetailEdit!(jsonResponse(rEdit));
    await Promise.resolve();
    await Promise.resolve();
    expect(store.recipes.find((r) => r.id === 'race-edit')?.title).toBe('保存済みタイトル');
    expect((await storage.getRecipe('race-edit'))?.title).toBe('保存済みタイトル');

    // 2. Start detail GET for race-del and full sync, then update race-edit and delete race-del before either resolves.
    store.navigateToRecipe('race-del');
    const fullSyncPromise = store.syncWithServer({ silent: false });
    await store.updateRecipe('race-edit', { title: 'フル同期中に保存済み' });
    await store.removeRecipe('race-del');

    resolveDetailDel!(jsonResponse(rDelete));
    resolveFullSync!(
      jsonResponse({
        recipes: [
          rEdit, // stale pre-edit snapshot
          rDelete, // stale pre-delete snapshot
          { ...rOther, title: '他端末から更新', updated_at: '2026-12-27T12:15:00Z' },
        ],
        server_time: '2026-12-27T12:16:00Z',
      }),
    );
    await fullSyncPromise;
    expect(store.recipes.find((r) => r.id === 'race-edit')?.title).toBe('フル同期中に保存済み');
    expect((await storage.getRecipe('race-edit'))?.title).toBe('フル同期中に保存済み');
    expect(store.recipes.some((r) => r.id === 'race-del')).toBe(false);
    expect(await storage.getRecipe('race-del')).toBeNull();
    expect(store.recipes.find((r) => r.id === 'race-other')?.title).toBe('他端末から更新');

    // 3. Start an in-flight PATCH on race-edit, then start a differential sync whose GET resolves
    //    with stale data while the PATCH is still in flight -> optimistic/saved edit must survive.
    const secondPatchPromise = store.updateRecipe('race-edit', { title: '進行中PATCHタイトル' });
    const diffSyncPromise = store.syncWithServer({ silent: true });
    resolveDiffSync!(
      jsonResponse({
        recipes: [
          { ...rEdit, title: '古いポーリング結果', updated_at: '2026-12-27T12:17:00Z' },
          { ...rOther, title: '差分同期で更新', updated_at: '2026-12-27T12:18:00Z' },
        ],
        server_time: '2026-12-27T12:19:00Z',
      }),
    );
    await diffSyncPromise;
    expect(store.recipes.find((r) => r.id === 'race-edit')?.title).toBe('進行中PATCHタイトル');
    expect(store.recipes.find((r) => r.id === 'race-other')?.title).toBe('差分同期で更新');

    resolveInflightPatch!(
      jsonResponse({ ...rEdit, title: '進行中PATCHタイトル', updated_at: '2026-12-27T12:20:00Z' }),
    );
    await secondPatchPromise;
    expect(store.recipes.find((r) => r.id === 'race-edit')?.title).toBe('進行中PATCHタイトル');

    store.destroy();
  });

  it('retries PATCH from offline state, rolls back if still offline, and recovers to online on success (Major 4)', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const cached = makeRealRecipe({
      id: 'off-1',
      title: 'キャッシュ済',
      cover_image: 'https://example.com/keep.jpg',
    });
    await storage.upsertRecipe(cached);
    await storage.setLastSyncedAt('2026-12-27T09:00:00Z');

    let networkOnline = false;
    const mockFetch = vi.fn(async (input: string, init?: RequestInit) => {
      if (!networkOnline) {
        throw new TypeError('offline');
      }
      if (input === '/api/recipes/off-1' && init?.method === 'PATCH') {
        const body = JSON.parse(String(init.body)) as Record<string, unknown>;
        return jsonResponse({ ...cached, ...body, updated_at: '2026-12-27T12:30:00Z' });
      }
      return jsonResponse({}, 404);
    });
    vi.stubGlobal('fetch', mockFetch);

    const offlineStore = new RecipeStore(storage);
    await offlineStore.init();
    expect(offlineStore.syncState).toBe('offline');

    // Still offline -> attempts PATCH, fails, rolls back memory & IndexedDB, stays offline.
    await expect(offlineStore.updateRecipe('off-1', { title: '失敗する変更' })).rejects.toThrow();
    expect(offlineStore.recipes[0].title).toBe('キャッシュ済');
    expect((await storage.getRecipe('off-1'))?.title).toBe('キャッシュ済');
    expect(offlineStore.syncState).toBe('offline');

    // Network comes back -> retrying save from editor succeeds and restores online state.
    networkOnline = true;
    const saved = await offlineStore.updateRecipe('off-1', { title: '復帰後の保存' });
    expect(saved.title).toBe('復帰後の保存');
    expect(offlineStore.recipes[0].title).toBe('復帰後の保存');
    expect((await storage.getRecipe('off-1'))?.title).toBe('復帰後の保存');
    expect(offlineStore.syncState).toBe('online');

    offlineStore.destroy();
  });

  it('purges on 404, preserves omitted cover_image, guards concurrent updates, and resets edited checklists', async () => {
    const storage2 = createStructuredCloneEnforcingStorage();
    const r1 = makeRealRecipe({
      id: 'conc-1',
      title: '初期タイトル',
      cover_image: 'https://example.com/keep.jpg',
    });
    const rGone = makeRealRecipe({ id: 'gone-1', title: '削除済レシピ' });

    let rejectFirstPatch: ((err: Error) => void) | null = null;
    let capturedBody: Record<string, unknown> | null = null;
    let patchCount = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [r1, rGone], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input === '/api/recipes/gone-1' && init?.method === 'PATCH') {
          return Promise.resolve(new Response('not found', { status: 404 }));
        }
        if (input === '/api/recipes/conc-1' && init?.method === 'PATCH') {
          patchCount += 1;
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          if (patchCount === 1) {
            return new Promise<Response>((_resolve, reject) => {
              rejectFirstPatch = reject;
            });
          }
          capturedBody = body;
          return Promise.resolve(
            jsonResponse({
              ...r1,
              ...body,
              updated_at: '2026-12-27T12:20:00Z',
            }),
          );
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage2);
    await store.init();
    store.navigateToRecipe('conc-1');
    await store.toggleIngredientCheck('conc-1', 0);
    await store.toggleStepComplete('conc-1', 1);

    // First update hangs, second update succeeds with omitted cover_image and edited steps.
    const first = store.updateRecipe('conc-1', { title: '失敗する先行更新' });
    const second = await store.updateRecipe('conc-1', {
      title: '成功した後続更新',
      steps: [{ order: 1, instruction: '新しい手順', tip: null }],
    });
    expect(second.title).toBe('成功した後続更新');
    expect(capturedBody).not.toBeNull();
    expect('cover_image' in capturedBody!).toBe(false);
    expect(store.recipes.find((r) => r.id === 'conc-1')?.cover_image).toBe(
      'https://example.com/keep.jpg',
    );
    expect(store.checklist.completedSteps).toEqual([]);
    expect(store.checklist.checkedIngredients).toEqual([0]);

    // When first update finally fails, it must NOT roll back the newer succeeded update.
    rejectFirstPatch!(new Error('late failure'));
    await expect(first).rejects.toThrow('late failure');
    expect(store.recipes.find((r) => r.id === 'conc-1')?.title).toBe('成功した後続更新');

    // 404 response purges recipe instead of resurrecting previous state.
    await expect(store.updateRecipe('gone-1', { title: '更新' })).rejects.toThrow();
    expect(store.recipes.some((r) => r.id === 'gone-1')).toBe(false);
    expect(await storage2.getRecipe('gone-1')).toBeNull();

    store.destroy();
  });

  it('sends DELETE/PATCH to server during syncing state so deletions and edits do not revert on next sync', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const rDel = makeRealRecipe({ id: 'sync-del', title: '同期中に削除', updated_at: '2026-12-27T10:00:00Z' });
    const rFav = makeRealRecipe({ id: 'sync-fav', title: '同期中にお気に入り', is_favorite: false, memo: '', updated_at: '2026-12-27T10:01:00Z' });

    let serverRecipes = [rDel, rFav];
    let resolveSecondSync: ((res: Response) => void) | null = null;
    let listCallCount = 0;
    let deleteCallCount = 0;
    let favPatchCount = 0;
    let memoPatchCount = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          listCallCount += 1;
          if (listCallCount === 1) {
            return Promise.resolve(
              jsonResponse({ recipes: serverRecipes, server_time: '2026-12-27T12:00:00Z' }),
            );
          }
          if (listCallCount === 2) {
            return new Promise<Response>((resolve) => {
              resolveSecondSync = resolve;
            });
          }
          return Promise.resolve(
            jsonResponse({ recipes: serverRecipes, server_time: '2026-12-27T12:10:00Z' }),
          );
        }
        if (input === '/api/recipes/sync-del' && init?.method === 'DELETE') {
          deleteCallCount += 1;
          serverRecipes = serverRecipes.filter((r) => r.id !== 'sync-del');
          return Promise.resolve(new Response(null, { status: 204 }));
        }
        if (input === '/api/recipes/sync-fav' && init?.method === 'PATCH') {
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          if ('is_favorite' in body) favPatchCount += 1;
          if ('memo' in body) memoPatchCount += 1;
          serverRecipes = serverRecipes.map((r) =>
            r.id === 'sync-fav' ? { ...r, ...body, updated_at: '2026-12-27T12:05:00Z' } : r,
          );
          return Promise.resolve(jsonResponse(serverRecipes.find((r) => r.id === 'sync-fav')));
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // Start manual full refresh -> syncState becomes 'syncing'.
    const fullSync = store.syncWithServer({ silent: false });
    expect(store.syncState).toBe('syncing');

    await store.removeRecipe('sync-del');
    await store.toggleFavorite('sync-fav');
    await store.saveMemo('sync-fav', '同期中メモ');

    expect(deleteCallCount).toBe(1);
    expect(favPatchCount).toBe(1);
    expect(memoPatchCount).toBe(1);

    // Resolve stale full sync with pre-mutation server snapshot.
    resolveSecondSync!(
      jsonResponse({ recipes: [rDel, rFav], server_time: '2026-12-27T12:02:00Z' }),
    );
    await fullSync;

    // Follow-up full sync from server confirms deletion and edits persisted.
    await store.syncWithServer({ silent: false });
    expect(store.recipes.some((r) => r.id === 'sync-del')).toBe(false);
    expect(store.recipes.find((r) => r.id === 'sync-fav')?.is_favorite).toBe(true);
    expect(store.recipes.find((r) => r.id === 'sync-fav')?.memo).toBe('同期中メモ');

    store.destroy();
  });

  it('does not advance lastSyncedAt when differential sync skips a protected item, so enriching->ready is picked up on next poll', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const enriching = makeRealRecipe({
      id: 'enr-poll',
      status: 'enriching',
      is_favorite: false,
      updated_at: '2026-12-27T10:00:00Z',
    });
    const readyFromServer = {
      ...enriching,
      status: 'ready' as const,
      is_favorite: true,
      title: '補完完了レシピ',
      updated_at: '2026-12-27T12:01:00Z',
    };

    let resolveFavPatch: ((res: Response) => void) | null = null;
    let resolveFirstDiff: ((res: Response) => void) | null = null;
    const requestedUrls: string[] = [];

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (init?.method === 'GET') {
          requestedUrls.push(input);
        }
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [enriching], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input === '/api/recipes/enr-poll' && init?.method === 'PATCH') {
          return new Promise<Response>((resolve) => {
            resolveFavPatch = resolve;
          });
        }
        if (input.startsWith('/api/recipes?updated_since=') && init?.method === 'GET') {
          if (!resolveFirstDiff) {
            return new Promise<Response>((resolve) => {
              resolveFirstDiff = resolve;
            });
          }
          // Second poll only returns readyFromServer if updated_since <= 12:01:00Z.
          const since = decodeURIComponent(input.split('updated_since=')[1] ?? '');
          const list = since <= readyFromServer.updated_at ? [readyFromServer] : [];
          return Promise.resolve(
            jsonResponse({ recipes: list, server_time: '2026-12-27T12:05:00Z' }),
          );
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.lastSyncedAt).toBe('2026-12-27T12:00:00Z');

    // Start favorite PATCH while enriching, then start differential poll that returns ready.
    const favPromise = store.toggleFavorite('enr-poll');
    const diff1 = store.syncWithServer({ silent: true });

    await vi.waitFor(() => {
      expect(resolveFavPatch).not.toBeNull();
      expect(resolveFirstDiff).not.toBeNull();
    });

    resolveFavPatch!(jsonResponse({ ...enriching, is_favorite: true, updated_at: '2026-12-27T12:00:30Z' }));
    await favPromise;

    resolveFirstDiff!(
      jsonResponse({ recipes: [readyFromServer], server_time: '2026-12-27T12:02:00Z' }),
    );
    await diff1;

    // Because enr-poll was skipped by protection, lastSyncedAt must NOT advance past 12:00:00Z.
    expect(store.lastSyncedAt).toBe('2026-12-27T12:00:00Z');
    expect(store.recipes[0].status).toBe('enriching');

    // Next differential poll re-queries from 12:00:00Z and picks up the ready status cleanly.
    await store.syncWithServer({ silent: true });
    expect(store.recipes[0].status).toBe('ready');
    expect(store.recipes[0].title).toBe('補完完了レシピ');
    expect(store.lastSyncedAt).toBe('2026-12-27T12:05:00Z');
    expect(requestedUrls[2]).toContain('2026-12-27T12%3A00%3A00Z');

    store.destroy();
  });

  it('survives multiple mutations interrupting async storage.replaceRecipes during full sync', async () => {
    const inner = createStructuredCloneEnforcingStorage();
    const r1 = makeRealRecipe({ id: 'st-1', title: '初期1', updated_at: '2026-12-27T10:00:00Z' });
    const r2 = makeRealRecipe({ id: 'st-2', title: '初期2', updated_at: '2026-12-27T10:01:00Z' });

    let replaceCalls = 0;
    const replaceResolvers: Array<() => void> = [];
    const delayedStorage: RecipeStorage = {
      ...inner,
      replaceRecipes: async (items) => {
        replaceCalls += 1;
        if (replaceCalls >= 2 && replaceCalls <= 3) {
          await new Promise<void>((resolve) => {
            replaceResolvers.push(resolve);
          });
        }
        await inner.replaceRecipes(items);
      },
    };

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [r1, r2], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/st-1' && init?.method === 'PATCH') {
          const patch = JSON.parse(String(init.body)) as Record<string, unknown>;
          return jsonResponse({ ...r1, ...patch, updated_at: '2026-12-27T12:05:00Z' });
        }
        if (input === '/api/recipes/st-2' && init?.method === 'DELETE') {
          return new Response(null, { status: 204 });
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(delayedStorage);
    await store.init();

    // Start a full sync whose replaceRecipes pauses twice while mutations M1 and M2 arrive.
    const fullSync = store.syncWithServer({ silent: false });
    await vi.waitFor(() => {
      expect(replaceResolvers.length).toBe(1);
    });

    // M1 arrives during first replaceRecipes await.
    await store.updateRecipe('st-1', { title: '割り込み更新1' });
    replaceResolvers[0]();

    await vi.waitFor(() => {
      expect(replaceResolvers.length).toBe(2);
    });

    // M2 arrives during second replaceRecipes await.
    await store.removeRecipe('st-2');
    replaceResolvers[1]();

    await fullSync;

    expect(store.recipes.map((r) => r.id)).toEqual(['st-1']);
    expect(store.recipes[0].title).toBe('割り込み更新1');
    expect((await inner.getAllRecipes()).map((r) => r.id)).toEqual(['st-1']);
    expect((await inner.getRecipe('st-1'))?.title).toBe('割り込み更新1');

    store.destroy();
  });

  it('does not resurrect rolled-back optimistic state when updateRecipe fails during full-sync replaceRecipes', async () => {
    const inner = createStructuredCloneEnforcingStorage();
    const r1 = makeRealRecipe({ id: 'rb-1', title: '元の正常タイトル', updated_at: '2026-12-27T10:00:00Z' });

    let replaceCalls = 0;
    let resolvePausedReplace: (() => void) | null = null;
    let rejectPatch: ((err: Error) => void) | null = null;

    const delayedStorage: RecipeStorage = {
      ...inner,
      replaceRecipes: async (items) => {
        replaceCalls += 1;
        if (replaceCalls === 2) {
          await new Promise<void>((resolve) => {
            resolvePausedReplace = resolve;
          });
        }
        await inner.replaceRecipes(items);
      },
    };

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [r1], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input === '/api/recipes/rb-1' && init?.method === 'PATCH') {
          return new Promise<Response>((_resolve, reject) => {
            rejectPatch = reject;
          });
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(delayedStorage);
    await store.init();

    // Start an updateRecipe that optimistically applies '失敗する編集' and hangs on PATCH.
    const failedUpdate = store.updateRecipe('rb-1', { title: '失敗する編集' });
    await vi.waitFor(() => {
      expect(rejectPatch).not.toBeNull();
    });

    // Start full sync -> pauses inside replaceRecipes holding the optimistic '失敗する編集'.
    const fullSync = store.syncWithServer({ silent: false });
    await vi.waitFor(() => {
      expect(resolvePausedReplace).not.toBeNull();
    });

    // PATCH fails and rolls back memory & storage to '元の正常タイトル' while replaceRecipes is paused.
    rejectPatch!(new Error('network error'));
    await expect(failedUpdate).rejects.toThrow('network error');
    expect(store.recipes[0].title).toBe('元の正常タイトル');

    // Now release the paused replaceRecipes -> convergence loop must re-run and keep rolled-back title.
    resolvePausedReplace!();
    await fullSync;

    expect(store.recipes[0].title).toBe('元の正常タイトル');
    expect((await inner.getRecipe('rb-1'))?.title).toBe('元の正常タイトル');

    store.destroy();
  });

  it('discards stale fetchSingleRecipe response so enriching detail GET never rolls back ready from syncWithServer', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const enriching = makeRealRecipe({
      id: 'enr-detail-race',
      title: '解析中レシピ',
      status: 'enriching',
      updated_at: '2026-12-27T12:00:00Z',
    });
    const readyFromDiff = makeRealRecipe({
      id: 'enr-detail-race',
      title: '解析完了レシピ',
      status: 'ready',
      updated_at: '2026-12-27T12:01:00Z',
    });

    let resolveDetailGet: ((res: Response) => void) | null = null;
    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [enriching], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input === '/api/recipes/enr-detail-race' && init?.method === 'GET') {
          return new Promise<Response>((resolve) => {
            resolveDetailGet = resolve;
          });
        }
        if (input.startsWith('/api/recipes?updated_since=') && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [readyFromDiff], server_time: '2026-12-27T12:02:00Z' }),
          );
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // 1. Navigate to enriching recipe -> kicks off fetchSingleRecipe.
    store.navigateToRecipe('enr-detail-race');
    await vi.waitFor(() => {
      expect(resolveDetailGet).not.toBeNull();
    });

    // 2. Differential sync completes first and upgrades recipe to ready.
    await store.syncWithServer({ silent: true });
    expect(store.recipes[0].status).toBe('ready');
    expect(store.recipes[0].title).toBe('解析完了レシピ');

    // 3. Stale detail GET finally returns enriching -> must be discarded in memory and IndexedDB.
    resolveDetailGet!(jsonResponse(enriching));
    // Drain full Response.json() + apiFetchRecipe + storage async chain.
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(store.recipes[0].status).toBe('ready');
    expect(store.recipes[0].title).toBe('解析完了レシピ');
    const stored = await storage.getRecipe('enr-detail-race');
    expect(stored?.status).toBe('ready');
    expect(stored?.title).toBe('解析完了レシピ');

    store.destroy();
  });

  it('preserves offline-saved memo and favorite by auto-merging them into subsequent updateRecipe PATCH after reconnect', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'off-merge-1',
      title: '元の料理名',
      memo: '元のメモ',
      is_favorite: false,
      updated_at: '2026-12-27T10:00:00Z',
    });
    await storage.upsertRecipe(initial);
    await storage.setLastSyncedAt('2026-12-27T10:00:00Z');

    let online = false;
    let serverRecipe = { ...initial };
    const patchBodies: Array<Record<string, unknown>> = [];

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (!online) {
          throw new TypeError('offline');
        }
        if (input === '/api/recipes/off-merge-1' && init?.method === 'PATCH') {
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          patchBodies.push(body);
          serverRecipe = {
            ...serverRecipe,
            ...body,
            updated_at: '2026-12-27T12:30:00Z',
          };
          return jsonResponse(serverRecipe);
        }
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [serverRecipe], server_time: '2026-12-27T12:35:00Z' });
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.syncState).toBe('offline');

    // Save memo and favorite while offline (stored locally only).
    await store.saveMemo('off-merge-1', 'オフラインで書いたメモ');
    await store.toggleFavorite('off-merge-1');
    expect(store.recipes[0].memo).toBe('オフラインで書いたメモ');
    expect(store.recipes[0].is_favorite).toBe(true);
    expect(patchBodies).toEqual([]);

    // Reconnect and update only the title via updateRecipe -> unsynced memo/favorite must merge into PATCH.
    online = true;
    const saved = await store.updateRecipe('off-merge-1', { title: '復帰後に変更した料理名' });
    expect(patchBodies).toHaveLength(1);
    expect(patchBodies[0]).toEqual({
      title: '復帰後に変更した料理名',
      memo: 'オフラインで書いたメモ',
      is_favorite: true,
    });
    expect(saved.title).toBe('復帰後に変更した料理名');
    expect(saved.memo).toBe('オフラインで書いたメモ');
    expect(saved.is_favorite).toBe(true);
    expect(store.recipes[0].memo).toBe('オフラインで書いたメモ');
    expect(store.recipes[0].is_favorite).toBe(true);
    expect((await storage.getRecipe('off-merge-1'))?.memo).toBe('オフラインで書いたメモ');
    expect((await storage.getRecipe('off-merge-1'))?.is_favorite).toBe(true);

    // Unsynced flags are cleared after success -> next title-only PATCH does not re-send memo/is_favorite.
    await store.updateRecipe('off-merge-1', { title: '2回目のタイトル変更' });
    expect(patchBodies).toHaveLength(2);
    expect(patchBodies[1]).toEqual({ title: '2回目のタイトル変更' });

    // Even when starting online, a failed memo/favorite PATCH must record unsynced local fields
    // and survive syncWithServer + subsequent updateRecipe merge after reconnect.
    online = false;
    await store.saveMemo('off-merge-1', '通信失敗で端末保存したメモ');
    await store.toggleFavorite('off-merge-1'); // true -> false
    expect(store.recipes[0].memo).toBe('通信失敗で端末保存したメモ');
    expect(store.recipes[0].is_favorite).toBe(false);

    online = true;
    await store.syncWithServer({ silent: false });
    expect(store.recipes[0].memo).toBe('通信失敗で端末保存したメモ');
    expect(store.recipes[0].is_favorite).toBe(false);

    const savedAfterFailure = await store.updateRecipe('off-merge-1', {
      title: '再復帰後のタイトル更新',
    });
    expect(patchBodies).toHaveLength(3);
    expect(patchBodies[2]).toEqual({
      title: '再復帰後のタイトル更新',
      memo: '通信失敗で端末保存したメモ',
      is_favorite: false,
    });
    expect(savedAfterFailure.memo).toBe('通信失敗で端末保存したメモ');
    expect(savedAfterFailure.is_favorite).toBe(false);

    store.destroy();
  });

  it('clears deletedRecipeIds when an offline-deleted recipe resurrects on sync so checklist resets on subsequent edit', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'resurrect-1',
      title: '復活するレシピ',
      updated_at: '2026-12-27T10:00:00Z',
    });
    await storage.upsertRecipe(initial);
    await storage.setLastSyncedAt('2026-12-27T10:00:00Z');

    let online = false;
    let serverRecipe = { ...initial };

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (!online) {
          throw new TypeError('offline');
        }
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({ recipes: [serverRecipe], server_time: '2026-12-27T12:00:00Z' });
        }
        if (input === '/api/recipes/resurrect-1' && init?.method === 'GET') {
          // Reject detail GET so syncWithServer alone must clear deletedRecipeIds.
          throw new TypeError('detail endpoint unavailable');
        }
        if (input === '/api/recipes/resurrect-1' && init?.method === 'PATCH') {
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          serverRecipe = {
            ...serverRecipe,
            ...body,
            updated_at: '2026-12-27T12:05:00Z',
          };
          return jsonResponse(serverRecipe);
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.syncState).toBe('offline');

    // Check ingredients & steps, then delete while offline (no server DELETE sent).
    store.navigateToRecipe('resurrect-1');
    await store.loadChecklist('resurrect-1');
    await store.toggleIngredientCheck('resurrect-1', 0);
    await store.toggleStepComplete('resurrect-1', 1);
    await store.removeRecipe('resurrect-1');
    expect(store.recipes).toEqual([]);
    expect(store.checklist).toEqual({
      recipeId: '',
      checkedIngredients: [],
      completedSteps: [],
    });

    // Reconnect and sync -> recipe resurrects from server, deletedRecipeIds must be cleared.
    online = true;
    await store.syncWithServer({ silent: false });
    expect(store.recipes.map((r) => r.id)).toEqual(['resurrect-1']);

    // Re-select resurrected recipe, wait for checklist load, then check items freshly.
    store.navigateToRecipe('resurrect-1');
    await store.loadChecklist('resurrect-1');
    await store.toggleIngredientCheck('resurrect-1', 0);
    await store.toggleStepComplete('resurrect-1', 1);
    expect(store.checklist.checkedIngredients).toEqual([0]);
    expect(store.checklist.completedSteps).toEqual([1]);
    expect((await storage.getChecklist('resurrect-1')).checkedIngredients).toEqual([0]);
    expect((await storage.getChecklist('resurrect-1')).completedSteps).toEqual([1]);

    // Edit ingredients and steps -> both checklists must reset cleanly and recipe must update.
    await store.updateRecipe('resurrect-1', {
      title: '復活後に編集したレシピ',
      ingredients: [
        ...initial.ingredients,
        { name: 'しょうが', amount: 1, unit: 'かけ', note: null, group: null },
      ],
      steps: [{ order: 1, instruction: '復活後の新しい手順', tip: null }],
    });
    expect(store.recipes[0].title).toBe('復活後に編集したレシピ');
    expect((await storage.getRecipe('resurrect-1'))?.title).toBe('復活後に編集したレシピ');
    expect(store.checklist.checkedIngredients).toEqual([]);
    expect(store.checklist.completedSteps).toEqual([]);
    const persistedChecklist = await storage.getChecklist('resurrect-1');
    expect(persistedChecklist.checkedIngredients).toEqual([]);
    expect(persistedChecklist.completedSteps).toEqual([]);

    store.destroy();
  });

  it('prevents delayed syncWithServer from rolling back newer fetchSingleRecipe ready state and ignores client clock skew', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const enriching = makeRealRecipe({
      id: 'sync-race-1',
      title: '解析中レシピ',
      status: 'enriching',
      updated_at: '2026-12-27T12:00:00Z',
    });
    const readyFromDetail = makeRealRecipe({
      id: 'sync-race-1',
      title: '詳細GETで先に取得した完了レシピ',
      status: 'ready',
      updated_at: '2026-12-27T12:01:00Z',
    });

    let resolveDelayedDiff: ((res: Response) => void) | null = null;
    let failNextMemoPatch = false;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [enriching], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input.startsWith('/api/recipes?updated_since=') && init?.method === 'GET') {
          return new Promise<Response>((resolve) => {
            resolveDelayedDiff = resolve;
          });
        }
        if (input === '/api/recipes/sync-race-1' && init?.method === 'GET') {
          return Promise.resolve(jsonResponse(readyFromDetail));
        }
        if (input === '/api/recipes/sync-race-1' && init?.method === 'PATCH') {
          if (failNextMemoPatch) {
            return Promise.reject(new TypeError('transient failure'));
          }
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          return Promise.resolve(
            jsonResponse({ ...readyFromDetail, ...body, updated_at: '2026-12-27T12:02:00Z' }),
          );
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // 1. Even if a failed memo save leaves a future client-clock updated_at locally,
    //    fetchSingleRecipe must compare against serverUpdatedAt and still accept readyFromDetail.
    const isoSpy = vi
      .spyOn(Date.prototype, 'toISOString')
      .mockReturnValueOnce('2099-01-01T00:00:00.000Z');
    failNextMemoPatch = true;
    await store.saveMemo('sync-race-1', '端末時計が未来のメモ');
    isoSpy.mockRestore();
    failNextMemoPatch = false;
    expect(store.recipes[0].updated_at > readyFromDetail.updated_at).toBe(true);

    // 2. Start delayed differential sync that will eventually return stale enriching.
    const delayedDiff = store.syncWithServer({ silent: true });
    await vi.waitFor(() => {
      expect(resolveDelayedDiff).not.toBeNull();
    });

    // 3. Navigate to detail -> fetchSingleRecipe returns readyFromDetail first (preserving unsynced memo).
    store.navigateToRecipe('sync-race-1');
    await vi.waitFor(() => {
      expect(store.recipes[0].status).toBe('ready');
    });
    expect(store.recipes[0].title).toBe('詳細GETで先に取得した完了レシピ');
    expect(store.recipes[0].memo).toBe('端末時計が未来のメモ');

    // 4. Delayed diff sync resolves with stale enriching -> must NOT roll back ready state.
    resolveDelayedDiff!(
      jsonResponse({ recipes: [enriching], server_time: '2026-12-27T12:00:30Z' }),
    );
    await delayedDiff;

    expect(store.recipes[0].status).toBe('ready');
    expect(store.recipes[0].title).toBe('詳細GETで先に取得した完了レシピ');
    expect(store.recipes[0].memo).toBe('端末時計が未来のメモ');
    const stored = await storage.getRecipe('sync-race-1');
    expect(stored?.status).toBe('ready');
    expect(stored?.title).toBe('詳細GETで先に取得した完了レシピ');

    store.destroy();
  });

  it('preserves concurrent online saveMemo and toggleFavorite and drops stale failures after delete', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'conc-local-1',
      title: '並行メモお気に入り',
      memo: '旧メモ',
      is_favorite: false,
      updated_at: '2026-12-27T10:00:00Z',
    });

    let resolveMemoPatch: ((res: Response) => void) | null = null;
    let rejectDeleteMemoPatch: ((err: Error) => void) | null = null;
    let memoPatchCount = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [initial], server_time: '2026-12-27T12:00:00Z' }),
          );
        }
        if (input === '/api/recipes/conc-local-1' && init?.method === 'PATCH') {
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          if ('memo' in body) {
            memoPatchCount += 1;
            if (memoPatchCount === 1) {
              return new Promise<Response>((resolve) => {
                resolveMemoPatch = resolve;
              });
            }
            return new Promise<Response>((_resolve, reject) => {
              rejectDeleteMemoPatch = reject;
            });
          }
          if ('is_favorite' in body) {
            // Responds with stale memo before first memo PATCH finishes.
            return Promise.resolve(
              jsonResponse({
                ...initial,
                memo: '旧メモ',
                is_favorite: Boolean(body.is_favorite),
                updated_at: '2026-12-27T12:01:00Z',
              }),
            );
          }
        }
        if (input === '/api/recipes/conc-local-1' && init?.method === 'DELETE') {
          return Promise.resolve(new Response(null, { status: 204 }));
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // Start slow saveMemo, then immediately toggleFavorite which resolves first with stale memo.
    const memoPromise = store.saveMemo('conc-local-1', '新メモ');
    await store.toggleFavorite('conc-local-1');
    expect(store.recipes[0].is_favorite).toBe(true);
    expect(store.recipes[0].memo).toBe('新メモ');

    await vi.waitFor(() => {
      expect(resolveMemoPatch).not.toBeNull();
    });
    resolveMemoPatch!(
      jsonResponse({
        ...initial,
        memo: '新メモ',
        is_favorite: true,
        updated_at: '2026-12-27T12:02:00Z',
      }),
    );
    await memoPromise;
    expect(store.recipes[0].memo).toBe('新メモ');
    expect(store.recipes[0].is_favorite).toBe(true);

    // Start another memo save, delete the recipe while it is in flight, then fail the memo PATCH.
    const doomedMemo = store.saveMemo('conc-local-1', '削除後に失敗するメモ');
    await vi.waitFor(() => {
      expect(rejectDeleteMemoPatch).not.toBeNull();
    });
    await store.removeRecipe('conc-local-1');
    rejectDeleteMemoPatch!(new TypeError('network down'));
    await doomedMemo;

    // If the recipe ever reappears from server, the stale failed memo must NOT be re-applied.
    await store.syncWithServer({ silent: false });
    expect(store.recipes[0].memo).toBe('旧メモ');

    store.destroy();
  });

  it('clears stale inflightLocalFields when overwritten offline or when a superseding updateRecipe fails', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'inflight-leak-1',
      title: '初期タイトル',
      memo: '初期メモ',
      is_favorite: false,
      updated_at: '2026-12-27T10:00:00Z',
    });

    let serverMemo = '初期メモ';
    let online = true;
    let rejectFirstMemo: ((err: Error) => void) | null = null;
    let rejectThirdMemo: ((err: Error) => void) | null = null;
    let failNextUpdate = false;
    let memoCalls = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (!online) {
          return Promise.reject(new TypeError('offline'));
        }
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({
              recipes: [{ ...initial, memo: serverMemo, updated_at: '2026-12-27T12:10:00Z' }],
              server_time: '2026-12-27T12:10:00Z',
            }),
          );
        }
        if (input === '/api/recipes/inflight-leak-1' && init?.method === 'PATCH') {
          const body = JSON.parse(String(init.body)) as Record<string, unknown>;
          if ('title' in body) {
            if (failNextUpdate) {
              return Promise.resolve(new Response('server error', { status: 500 }));
            }
            if (typeof body.memo === 'string') {
              serverMemo = body.memo;
            }
            return Promise.resolve(
              jsonResponse({
                ...initial,
                ...body,
                memo: serverMemo,
                updated_at: '2026-12-27T12:20:00Z',
              }),
            );
          }
          memoCalls += 1;
          if (memoCalls === 1) {
            return new Promise<Response>((_resolve, reject) => {
              rejectFirstMemo = reject;
            });
          }
          if (memoCalls === 2) {
            return new Promise<Response>((_resolve, reject) => {
              rejectThirdMemo = reject;
            });
          }
          if (typeof body.memo === 'string') {
            serverMemo = body.memo;
          }
          return Promise.resolve(
            jsonResponse({ ...initial, memo: serverMemo, updated_at: '2026-12-27T12:30:00Z' }),
          );
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // Case A: Online saveMemo('メモ1') in flight -> transition offline -> saveMemo('メモ2') offline
    // -> stale 'メモ1' fails -> reconnect sync must keep 'メモ2', never rolling back to 'メモ1'.
    const firstMemo = store.saveMemo('inflight-leak-1', 'メモ1');
    await vi.waitFor(() => {
      expect(rejectFirstMemo).not.toBeNull();
    });

    online = false;
    await store.syncWithServer({ silent: false });
    expect(store.syncState).toBe('offline');

    await store.saveMemo('inflight-leak-1', 'メモ2');
    rejectFirstMemo!(new TypeError('timed out'));
    await firstMemo;

    online = true;
    await store.syncWithServer({ silent: false });
    expect(store.recipes[0].memo).toBe('メモ2');

    // Sync 'メモ2' cleanly via updateRecipe to clear unsynced state.
    await store.updateRecipe('inflight-leak-1', { title: '同期済タイトル' });
    expect(serverMemo).toBe('メモ2');

    // Case B: Online saveMemo('メモA') in flight -> updateRecipe({ title, memo: 'メモB' }) fails with 500
    // -> stale 'メモA' fails -> syncWithServer before any follow-up saveMemo must preserve 'メモA'
    //    (not leaked 'メモB' and not rolled back to server 'メモ2').
    const inflightA = store.saveMemo('inflight-leak-1', 'メモA');
    await vi.waitFor(() => {
      expect(rejectThirdMemo).not.toBeNull();
    });

    failNextUpdate = true;
    await expect(
      store.updateRecipe('inflight-leak-1', { title: '失敗する編集', memo: 'メモB' }),
    ).rejects.toThrow();
    failNextUpdate = false;

    rejectThirdMemo!(new TypeError('late fail'));
    await inflightA;

    await store.syncWithServer({ silent: false });
    expect(store.recipes[0].memo).toBe('メモA');

    // Now an online saveMemo('メモC') succeeds and clears unsynced state.
    await store.saveMemo('inflight-leak-1', 'メモC');
    await store.syncWithServer({ silent: false });
    expect(store.recipes[0].memo).toBe('メモC');

    // Case C: Standalone updateRecipe failure with no prior inflight memo must not leak 'メモX'.
    failNextUpdate = true;
    await expect(
      store.updateRecipe('inflight-leak-1', { title: '失敗する編集2', memo: 'メモX' }),
    ).rejects.toThrow();
    failNextUpdate = false;

    await store.syncWithServer({ silent: false });
    expect(store.recipes[0].memo).toBe('メモC');

    store.destroy();
  });

  it('locks app without falling back to demo recipes on startup auth_required or HTTP 401, and unlocks via login()', async () => {
    const lsMap = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      get length() {
        return lsMap.size;
      },
      clear: () => lsMap.clear(),
      getItem: (k: string) => (lsMap.has(k) ? (lsMap.get(k) ?? null) : null),
      key: (i: number) => Array.from(lsMap.keys())[i] ?? null,
      removeItem: (k: string) => {
        lsMap.delete(k);
      },
      setItem: (k: string, v: string) => {
        lsMap.set(k, String(v));
      },
    } as Storage);

    setSessionToken('expired-or-rotated-token');
    const storage = createStructuredCloneEnforcingStorage();
    const real = makeRealRecipe({ id: 'private-1', title: '個人レシピ' });
    await storage.upsertRecipe(real);

    let activeToken = 'v1.1893456000.0123456789abcdef0123456789abcdef.sig';
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        const auth = (init?.headers as Record<string, string> | undefined)?.Authorization;
        if (input === '/api/auth/status') {
          return jsonResponse({
            auth_required: true,
            authenticated: auth === `Bearer ${activeToken}`,
          });
        }
        if (input === '/api/auth/login' && init?.method === 'POST') {
          const body = JSON.parse(String(init.body)) as { passcode?: string };
          if (body.passcode === 'my-secret') {
            return jsonResponse({
              auth_required: true,
              token: activeToken,
              expires_at: '2027-01-27T00:00:00Z',
            });
          }
          return jsonResponse({ error: 'invalid passcode' }, 401);
        }
        if (input === '/api/recipes') {
          if (auth !== `Bearer ${activeToken}`) {
            return jsonResponse({ error: 'invalid authorization token' }, 401);
          }
          return jsonResponse({ recipes: [real], server_time: '2026-12-28T12:00:00Z' });
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // Invalid stored token was cleared; app is locked and does NOT fall back to demo data.
    expect(store.authRequired).toBe(true);
    expect(store.authenticated).toBe(false);
    expect(store.isLocked).toBe(true);
    expect(store.checkingAuth).toBe(false);
    expect(store.syncState).not.toBe('demo');
    expect(store.recipes).toEqual([]);
    expect(getSessionToken()).toBe('');

    // Wrong passcode fails with 401 and keeps app locked.
    await expect(store.login('wrong')).rejects.toMatchObject({ status: 401 });
    expect(store.isLocked).toBe(true);

    // Valid passcode saves session token to localStorage and syncs recipes immediately.
    await store.login('my-secret');
    expect(lsMap.get(SESSION_TOKEN_STORAGE_KEY)).toBe(activeToken);
    expect(store.authRequired).toBe(true);
    expect(store.authenticated).toBe(true);
    expect(store.isLocked).toBe(false);
    expect(store.syncState).toBe('online');
    expect(store.recipes.map((r) => r.id)).toEqual(['private-1']);

    // Mid-session key rotation -> API returns 401 -> clears token and locks app without demo fallback.
    activeToken = 'v1.1893456000.fedcba9876543210fedcba9876543210.newsig';
    await store.syncWithServer({ silent: false });
    expect(store.isLocked).toBe(true);
    expect(store.syncState).not.toBe('demo');
    expect(store.recipes).toEqual([]);
    expect(getSessionToken()).toBe('');

    // Re-login then manual lock() clears token, recipes, and IndexedDB cache.
    await store.login('my-secret');
    expect(store.isLocked).toBe(false);
    expect(store.recipes.map((r) => r.id)).toEqual(['private-1']);

    await store.lock();
    expect(store.isLocked).toBe(true);
    expect(store.recipes).toEqual([]);
    expect(getSessionToken()).toBe('');
    expect(await storage.getAllRecipes()).toEqual([]);

    store.destroy();
  });

  it('locks app instead of demo fallback when /api/recipes directly returns 401, while preserving offline IndexedDB when genuinely offline', async () => {
    const lsMap = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      get length() {
        return lsMap.size;
      },
      clear: () => lsMap.clear(),
      getItem: (k: string) => (lsMap.has(k) ? (lsMap.get(k) ?? null) : null),
      key: (i: number) => Array.from(lsMap.keys())[i] ?? null,
      removeItem: (k: string) => {
        lsMap.delete(k);
      },
      setItem: (k: string, v: string) => {
        lsMap.set(k, String(v));
      },
    } as Storage);

    // 1. Direct 401 on /api/recipes (even if /api/auth/status errored) must lock without demo data.
    const storage1 = createStructuredCloneEnforcingStorage();
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string) => {
        if (input === '/api/auth/status') {
          return new Response('unavailable', { status: 503 });
        }
        return jsonResponse({ error: 'missing or invalid authorization token' }, 401);
      }),
    );
    const store1 = new RecipeStore(storage1);
    await store1.init();
    expect(store1.isLocked).toBe(true);
    expect(store1.syncState).not.toBe('demo');
    expect(store1.recipes).toEqual([]);
    store1.destroy();

    // 2. Authenticated user with cached IndexedDB recipes who goes genuinely offline retains offline access.
    setSessionToken('v1.1893456000.0123456789abcdef0123456789abcdef.sig');
    const storage2 = createStructuredCloneEnforcingStorage();
    const cached = makeRealRecipe({ id: 'offline-authed-1', title: 'オフライン調理用レシピ' });
    await storage2.upsertRecipe(cached);
    await storage2.setLastSyncedAt('2026-12-28T10:00:00Z');

    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Failed to fetch');
      }),
    );

    const store2 = new RecipeStore(storage2);
    await store2.init();
    expect(store2.isLocked).toBe(false);
    expect(store2.authRequired).toBe(true);
    expect(store2.authenticated).toBe(true);
    expect(store2.syncState).toBe('offline');
    expect(store2.recipes.map((r) => r.id)).toEqual(['offline-authed-1']);
    store2.destroy();
  });

  it('prevents stale in-flight sync/401 races across lock() and re-login, wipes IndexedDB on 401, and never shows demo when authRequired', async () => {
    const lsMap = new Map<string, string>();
    vi.stubGlobal('localStorage', {
      get length() {
        return lsMap.size;
      },
      clear: () => lsMap.clear(),
      getItem: (k: string) => (lsMap.has(k) ? (lsMap.get(k) ?? null) : null),
      key: (i: number) => Array.from(lsMap.keys())[i] ?? null,
      removeItem: (k: string) => {
        lsMap.delete(k);
      },
      setItem: (k: string, v: string) => {
        lsMap.set(k, String(v));
      },
    } as Storage);

    const storage = createStructuredCloneEnforcingStorage();
    const real = makeRealRecipe({ id: 'race-auth-1', title: '秘密のレシピ' });
    setSessionToken('tok-v1');

    let resolveStaleSync: ((res: Response) => void) | null = null;
    let recipesCall = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/auth/status') {
          return Promise.resolve(jsonResponse({ auth_required: true, authenticated: true }));
        }
        if (input === '/api/auth/login' && init?.method === 'POST') {
          return Promise.resolve(
            jsonResponse({
              auth_required: true,
              token: 'tok-v2',
              expires_at: '2027-01-27T00:00:00Z',
            }),
          );
        }
        if (input === '/api/recipes') {
          recipesCall += 1;
          if (recipesCall === 1) {
            return Promise.resolve(
              jsonResponse({ recipes: [real], server_time: '2026-12-28T12:00:00Z' }),
            );
          }
          if (recipesCall === 2) {
            return new Promise<Response>((resolve) => {
              resolveStaleSync = resolve;
            });
          }
          return Promise.resolve(
            jsonResponse({ recipes: [], server_time: '2026-12-28T12:05:00Z' }),
          );
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.recipes.map((r) => r.id)).toEqual(['race-auth-1']);

    // 1. Start sync, then manually lock() before sync resolves with 200 -> must stay locked & IndexedDB empty.
    const inflightSync = store.syncWithServer({ silent: false });
    await store.lock();
    expect(store.isLocked).toBe(true);

    resolveStaleSync!(jsonResponse({ recipes: [real], server_time: '2026-12-28T12:01:00Z' }));
    await inflightSync;
    expect(store.isLocked).toBe(true);
    expect(store.recipes).toEqual([]);
    expect(await storage.getAllRecipes()).toEqual([]);

    // 2. Re-login when server has 0 recipes, then go offline -> must NOT fall back to DEMO_RECIPES!
    await store.login('passcode');
    expect(store.isLocked).toBe(false);
    expect(store.authRequired).toBe(true);
    expect(store.recipes).toEqual([]);

    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Offline');
      }),
    );
    await store.syncWithServer({ silent: false });
    expect(store.syncState).toBe('offline');
    expect(store.syncState).not.toBe('demo');
    expect(store.recipes).toEqual([]);
    store.destroy();

    // 3. Startup 401 wipes IndexedDB so a subsequent offline reload cannot bypass the lock screen.
    const storageRevoked = createStructuredCloneEnforcingStorage();
    await storageRevoked.upsertRecipe(real);
    setSessionToken('revoked-token');
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string) => {
        if (input === '/api/auth/status') {
          return jsonResponse({ auth_required: true, authenticated: false });
        }
        return jsonResponse({ error: 'unauthorized' }, 401);
      }),
    );
    const revokedStore = new RecipeStore(storageRevoked);
    await revokedStore.init();
    expect(revokedStore.isLocked).toBe(true);
    expect(await storageRevoked.getAllRecipes()).toEqual([]);
    revokedStore.destroy();

    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Offline');
      }),
    );
    const offlineAfterRevoke = new RecipeStore(storageRevoked);
    await offlineAfterRevoke.init();
    expect(offlineAfterRevoke.recipes.some((r) => r.id === 'race-auth-1')).toBe(false);
    offlineAfterRevoke.destroy();
  });

  it('updates list, shows duplicate toast, and navigates to existing recipe on 200 X-Recipe-Duplicate ingest response', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const existingOld = makeRealRecipe({
      id: 'existing-1',
      title: '元のトマトパスタ',
      status: 'processing',
      updated_at: '2026-12-27T10:00:00Z',
    });
    const existingLatest = makeRealRecipe({
      id: 'existing-1',
      title: '完成版トマトパスタ',
      status: 'ready',
      updated_at: '2026-12-27T10:05:00Z',
    });
    const newlyCreated = makeRealRecipe({
      id: 'new-2',
      title: 'レシピを解析中...',
      status: 'processing',
      updated_at: '2026-12-27T10:10:00Z',
    });

    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string, init?: RequestInit) => {
        if (input === '/api/auth/status') {
          return jsonResponse({ auth_required: false, authenticated: true });
        }
        if (input === '/api/recipes' && init?.method === 'GET') {
          return jsonResponse({
            recipes: [existingOld],
            server_time: '2026-12-27T10:01:00Z',
          });
        }
        if (input === '/api/recipes/existing-1' && init?.method === 'GET') {
          return jsonResponse(existingLatest);
        }
        if (input === '/api/recipes/ingest' && init?.method === 'POST') {
          const body = JSON.parse(String(init.body)) as { source_url?: string };
          if (body.source_url?.includes('DUP')) {
            return new Response(JSON.stringify(existingLatest), {
              status: 200,
              headers: {
                'content-type': 'application/json',
                'x-recipe-duplicate': 'true',
              },
            });
          }
          return new Response(JSON.stringify(newlyCreated), {
            status: 202,
            headers: { 'content-type': 'application/json' },
          });
        }
        return jsonResponse({}, 404);
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();
    expect(store.recipes).toHaveLength(1);
    expect(store.recipes[0].title).toBe('元のトマトパスタ');

    // Duplicate ingest returns existing recipe with 200 + X-Recipe-Duplicate: true.
    const dupReturned = await store.submitIngest({
      source_url: 'https://www.instagram.com/reel/DUP/?igsh=xyz',
    });
    expect(dupReturned.id).toBe('existing-1');
    expect(dupReturned.title).toBe('完成版トマトパスタ');
    expect(store.recipes).toHaveLength(1);
    expect(store.recipes[0].title).toBe('完成版トマトパスタ');
    expect((await storage.getRecipe('existing-1'))?.title).toBe('完成版トマトパスタ');
    expect(store.toastMessage).toBe('このレシピはすでに登録済みです');
    expect(store.selectedRecipeId).toBe('existing-1');

    // Normal 202 ingest keeps existing creation flow and toast.
    const created = await store.submitIngest({
      source_url: 'https://www.instagram.com/reel/NEW/',
    });
    expect(created.id).toBe('new-2');
    expect(store.recipes).toHaveLength(2);
    expect(store.toastMessage).toBe('レシピの取り込みを開始しました');

    store.destroy();
  });

  it('protects in-flight edits, deletions, and auth lock during duplicate submitIngest and keeps demo mode intact', async () => {
    const storage = createStructuredCloneEnforcingStorage();
    const initial = makeRealRecipe({
      id: 'dup-race-1',
      title: '初期タイトル',
      memo: '',
      updated_at: '2026-12-27T10:00:00Z',
    });

    let resolvePatch: ((res: Response) => void) | null = null;
    let resolveDupIngest: ((res: Response) => void) | null = null;
    let resolveLockedIngest: ((res: Response) => void) | null = null;
    let ingestCall = 0;

    vi.stubGlobal(
      'fetch',
      vi.fn((input: string, init?: RequestInit) => {
        if (input === '/api/auth/status') {
          return Promise.resolve(jsonResponse({ auth_required: false, authenticated: true }));
        }
        if (input === '/api/recipes' && init?.method === 'GET') {
          return Promise.resolve(
            jsonResponse({ recipes: [initial], server_time: '2026-12-27T10:01:00Z' }),
          );
        }
        if (input === '/api/recipes/dup-race-1' && init?.method === 'PATCH') {
          return new Promise<Response>((resolve) => {
            resolvePatch = resolve;
          });
        }
        if (input === '/api/recipes/dup-race-1' && init?.method === 'DELETE') {
          return Promise.resolve(new Response(null, { status: 204 }));
        }
        if (input === '/api/recipes/ingest' && init?.method === 'POST') {
          ingestCall += 1;
          if (ingestCall === 1) {
            return new Promise<Response>((resolve) => {
              resolveDupIngest = resolve;
            });
          }
          if (ingestCall === 2) {
            return Promise.resolve(
              new Response(JSON.stringify(initial), {
                status: 200,
                headers: { 'content-type': 'application/json', 'x-recipe-duplicate': 'true' },
              }),
            );
          }
          return new Promise<Response>((resolve) => {
            resolveLockedIngest = resolve;
          });
        }
        return Promise.resolve(jsonResponse({}, 404));
      }),
    );

    const store = new RecipeStore(storage);
    await store.init();

    // 1. In-flight updateRecipe must NOT be clobbered or broken by a concurrent duplicate ingest response.
    const patchPromise = store.updateRecipe('dup-race-1', { title: '編集中タイトル' });
    const dupPromise = store.submitIngest({ source_url: 'https://www.instagram.com/reel/RACE1/' });
    resolveDupIngest!(
      new Response(JSON.stringify(initial), {
        status: 200,
        headers: { 'content-type': 'application/json', 'x-recipe-duplicate': 'true' },
      }),
    );
    const dupResult = await dupPromise;
    expect(dupResult.title).toBe('編集中タイトル');
    expect(store.recipes[0].title).toBe('編集中タイトル');

    resolvePatch!(
      jsonResponse({
        ...initial,
        title: '編集中タイトル',
        updated_at: '2026-12-27T10:05:00Z',
      }),
    );
    await patchPromise;
    expect(store.recipes[0].title).toBe('編集中タイトル');
    expect((await storage.getRecipe('dup-race-1'))?.title).toBe('編集中タイトル');

    // 2. Deleted recipe must NOT be resurrected by a duplicate ingest response.
    await store.removeRecipe('dup-race-1');
    await expect(
      store.submitIngest({ source_url: 'https://www.instagram.com/reel/RACE1/' }),
    ).rejects.toThrow('このレシピはすでに削除されています');
    expect(store.recipes).toEqual([]);
    expect(await storage.getRecipe('dup-race-1')).toBeNull();

    // 3. Locking during submitIngest must reject and not mutate state or navigate.
    const lockedIngest = store.submitIngest({ source_url: 'https://www.instagram.com/reel/LOCK/' });
    await store.lock();
    resolveLockedIngest!(
      new Response(JSON.stringify(initial), {
        status: 200,
        headers: { 'content-type': 'application/json', 'x-recipe-duplicate': 'true' },
      }),
    );
    await expect(lockedIngest).rejects.toThrow('認証が解除されました');
    expect(store.isLocked).toBe(true);
    expect(store.selectedRecipeId).toBeNull();
    expect(store.recipes).toEqual([]);
    store.destroy();

    // 4. Demo mode submitIngest remains functional and strictly in-memory.
    const demoStorage = createStructuredCloneEnforcingStorage();
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        throw new TypeError('Offline');
      }),
    );
    const demoStore = new RecipeStore(demoStorage);
    await demoStore.init();
    expect(demoStore.syncState).toBe('demo');
    const demoAdded = await demoStore.submitIngest({ caption: 'デモ用オムライス' });
    expect(demoAdded.title).toContain('デモ用オムライス');
    expect(demoStore.toastMessage).toBe('デモモードでレシピを追加しました');
    expect(await demoStorage.getAllRecipes()).toEqual([]);
    demoStore.destroy();
  });
});
