import { describe, expect, it } from 'vitest';
import { DEMO_RECIPES } from './demoData';
import { createStorage } from './storage';

describe('createStorage', () => {
  it('falls back cleanly to in-memory storage when indexedDB is unavailable', async () => {
    const storage = createStorage();
    expect(storage.isUsingFallback()).toBe(true);
    expect(await storage.getAllRecipes()).toEqual([]);
    expect(await storage.getLastSyncedAt()).toBeNull();
  });

  it('merges updated_since differential recipes and sorts by updated_at desc', async () => {
    const storage = createStorage({ forceMemory: true });
    const first = {
      ...DEMO_RECIPES[0],
      id: 'r1',
      title: 'Initial Title',
      updated_at: '2026-12-20T10:00:00Z',
    };
    const second = {
      ...DEMO_RECIPES[1],
      id: 'r2',
      title: 'Second Recipe',
      updated_at: '2026-12-21T10:00:00Z',
    };

    await storage.upsertRecipes([first, second]);
    await storage.setLastSyncedAt('2026-12-21T10:00:00Z');

    const updatedFirst = {
      ...first,
      title: 'Updated Title',
      updated_at: '2026-12-22T10:00:00Z',
    };
    await storage.upsertRecipes([updatedFirst]);

    const all = await storage.getAllRecipes();
    expect(all.map((r) => [r.id, r.title])).toEqual([
      ['r1', 'Updated Title'],
      ['r2', 'Second Recipe'],
    ]);
    expect(await storage.getLastSyncedAt()).toBe('2026-12-21T10:00:00Z');
  });

  it('persists normalized checklist state and removes it on recipe delete', async () => {
    const storage = createStorage({ forceMemory: true });
    const recipe = DEMO_RECIPES[0];

    await storage.upsertRecipe(recipe);
    await storage.saveChecklist({
      recipeId: recipe.id,
      checkedIngredients: [3, 1, 3, 0],
      completedSteps: [2, 1, 2],
    });

    const loaded = await storage.getChecklist(recipe.id);
    expect(loaded).toEqual({
      recipeId: recipe.id,
      checkedIngredients: [0, 1, 3],
      completedSteps: [1, 2],
    });

    await storage.deleteRecipe(recipe.id);
    expect(await storage.getRecipe(recipe.id)).toBeNull();
    expect(await storage.getChecklist(recipe.id)).toEqual({
      recipeId: recipe.id,
      checkedIngredients: [],
      completedSteps: [],
    });
  });

  it('clears all stores via clearAll', async () => {
    const storage = createStorage({ forceMemory: true });
    await storage.upsertRecipes(DEMO_RECIPES.slice(0, 2));
    await storage.setLastSyncedAt('2026-12-27T00:00:00Z');
    await storage.saveChecklist({
      recipeId: DEMO_RECIPES[0].id,
      checkedIngredients: [0],
      completedSteps: [1],
    });

    await storage.clearAll();
    expect(await storage.getAllRecipes()).toEqual([]);
    expect(await storage.getLastSyncedAt()).toBeNull();
    expect(await storage.getChecklist(DEMO_RECIPES[0].id)).toEqual({
      recipeId: DEMO_RECIPES[0].id,
      checkedIngredients: [],
      completedSteps: [],
    });
  });

  it('persists recursively Proxy-wrapped recipes and checklists without DataCloneError', async () => {
    function wrapDeepProxy<T extends object>(target: T): T {
      return new Proxy(target, {
        get(obj, prop, receiver) {
          const val = Reflect.get(obj, prop, receiver);
          if (val !== null && typeof val === 'object') {
            return wrapDeepProxy(val as object);
          }
          return val;
        },
      });
    }

    const proxiedRecipe = wrapDeepProxy(DEMO_RECIPES[0]);
    // Confirm raw Proxy would throw DataCloneError under structuredClone (as IndexedDB does).
    expect(() => structuredClone(proxiedRecipe)).toThrow();

    const storage = createStorage({ forceMemory: true });
    await expect(storage.upsertRecipe(proxiedRecipe)).resolves.toBeUndefined();
    await expect(storage.upsertRecipes([proxiedRecipe])).resolves.toBeUndefined();
    await expect(storage.replaceRecipes([proxiedRecipe])).resolves.toBeUndefined();

    const loaded = await storage.getRecipe(DEMO_RECIPES[0].id);
    expect(loaded).toEqual(DEMO_RECIPES[0]);
    // Returned value must be a pure structured-cloneable plain object.
    expect(() => structuredClone(loaded)).not.toThrow();

    const proxiedChecklist = wrapDeepProxy({
      recipeId: DEMO_RECIPES[0].id,
      checkedIngredients: [2, 0, 2],
      completedSteps: [1],
    });
    expect(() => structuredClone(proxiedChecklist)).toThrow();
    await expect(storage.saveChecklist(proxiedChecklist)).resolves.toBeUndefined();
    const loadedChecklist = await storage.getChecklist(DEMO_RECIPES[0].id);
    expect(loadedChecklist).toEqual({
      recipeId: DEMO_RECIPES[0].id,
      checkedIngredients: [0, 2],
      completedSteps: [1],
    });
    expect(() => structuredClone(loadedChecklist)).not.toThrow();
  });

  it('purges deleted recipes and orphaned checklists on replaceRecipes', async () => {
    const storage = createStorage({ forceMemory: true });
    const r1 = { ...DEMO_RECIPES[0], id: 'r1', updated_at: '2026-12-20T00:00:00Z' };
    const r2 = { ...DEMO_RECIPES[1], id: 'r2', updated_at: '2026-12-21T00:00:00Z' };
    const r3 = { ...DEMO_RECIPES[2], id: 'r3', updated_at: '2026-12-22T00:00:00Z' };

    await storage.upsertRecipes([r1, r2]);
    await storage.saveChecklist({ recipeId: 'r1', checkedIngredients: [0], completedSteps: [1] });
    await storage.saveChecklist({ recipeId: 'r2', checkedIngredients: [1], completedSteps: [2] });

    await storage.replaceRecipes([r2, r3]);

    const all = await storage.getAllRecipes();
    expect(all.map((r) => r.id)).toEqual(['r3', 'r2']);
    expect(await storage.getRecipe('r1')).toBeNull();
    expect(await storage.getChecklist('r1')).toEqual({
      recipeId: 'r1',
      checkedIngredients: [],
      completedSteps: [],
    });
    expect(await storage.getChecklist('r2')).toEqual({
      recipeId: 'r2',
      checkedIngredients: [1],
      completedSteps: [2],
    });
  });

  it('round-trips cover_image cleanly for both string and null values', async () => {
    const storage = createStorage({ forceMemory: true });
    const coverDataUrl = 'data:image/webp;base64,UklGRh4AAABXRUJQ';
    const withCover = {
      ...DEMO_RECIPES[0],
      id: 'cover-1',
      cover_image: coverDataUrl,
    };
    const withoutCover = {
      ...DEMO_RECIPES[1],
      id: 'cover-2',
      cover_image: null,
    };

    await storage.upsertRecipes([withCover, withoutCover]);
    expect((await storage.getRecipe('cover-1'))?.cover_image).toBe(coverDataUrl);
    expect((await storage.getRecipe('cover-2'))?.cover_image).toBeNull();

    // Clearing cover_image to null persists cleanly
    await storage.upsertRecipe({ ...withCover, cover_image: null });
    expect((await storage.getRecipe('cover-1'))?.cover_image).toBeNull();
  });

  it('normalizes legacy records missing the cover_image property to cover_image: null', async () => {
    const storage = createStorage({ forceMemory: true });
    const legacyRecord = { ...DEMO_RECIPES[0], id: 'legacy-no-cover' } as Record<string, unknown>;
    delete legacyRecord.cover_image;
    expect('cover_image' in legacyRecord).toBe(false);

    await storage.upsertRecipe(legacyRecord as unknown as (typeof DEMO_RECIPES)[number]);

    const loaded = await storage.getRecipe('legacy-no-cover');
    expect(loaded).not.toBeNull();
    expect('cover_image' in loaded!).toBe(true);
    expect(loaded?.cover_image).toBeNull();

    const all = await storage.getAllRecipes();
    expect(all).toHaveLength(1);
    expect('cover_image' in all[0]).toBe(true);
    expect(all[0].cover_image).toBeNull();
  });
});
