import type { Recipe, RecipeChecklistState } from './types';

const DEFAULT_DB_NAME = 'magician-db';
const DB_VERSION = 1;
const STORE_RECIPES = 'recipes';
const STORE_META = 'meta';
const STORE_CHECKLIST = 'checklist';
const META_LAST_SYNCED_KEY = 'lastSyncedAt';

export interface RecipeStorage {
  getAllRecipes(): Promise<Recipe[]>;
  getRecipe(id: string): Promise<Recipe | null>;
  upsertRecipes(recipes: readonly Recipe[]): Promise<void>;
  upsertRecipe(recipe: Recipe): Promise<void>;
  replaceRecipes(recipes: readonly Recipe[]): Promise<void>;
  deleteRecipe(id: string): Promise<void>;
  getLastSyncedAt(): Promise<string | null>;
  setLastSyncedAt(isoTimestamp: string): Promise<void>;
  getChecklist(recipeId: string): Promise<RecipeChecklistState>;
  saveChecklist(state: RecipeChecklistState): Promise<void>;
  clearAll(): Promise<void>;
  isUsingFallback(): boolean;
}

export interface CreateStorageOptions {
  dbName?: string;
  forceMemory?: boolean;
}

function sortByUpdatedDesc(recipes: Recipe[]): Recipe[] {
  return [...recipes].sort((a, b) => b.updated_at.localeCompare(a.updated_at));
}

export function cloneRecipe(recipe: Recipe): Recipe {
  return {
    id: String(recipe.id),
    owner_id: String(recipe.owner_id),
    title: String(recipe.title),
    summary: String(recipe.summary),
    servings: Number(recipe.servings),
    cook_time_minutes:
      recipe.cook_time_minutes === null || recipe.cook_time_minutes === undefined
        ? null
        : Number(recipe.cook_time_minutes),
    tags: Array.from(recipe.tags ?? [], (tag) => String(tag)),
    ingredients: Array.from(recipe.ingredients ?? [], (item) => ({
      name: String(item.name),
      amount:
        item.amount === null || item.amount === undefined ? null : Number(item.amount),
      unit: String(item.unit),
      note: item.note === null || item.note === undefined ? null : String(item.note),
      group: item.group === null || item.group === undefined ? null : String(item.group),
    })),
    steps: Array.from(recipe.steps ?? [], (step) => ({
      order: Number(step.order),
      instruction: String(step.instruction),
      tip: step.tip === null || step.tip === undefined ? null : String(step.tip),
    })),
    source_url:
      recipe.source_url === null || recipe.source_url === undefined
        ? null
        : String(recipe.source_url),
    source_author:
      recipe.source_author === null || recipe.source_author === undefined
        ? null
        : String(recipe.source_author),
    cover_image:
      recipe.cover_image === null || recipe.cover_image === undefined
        ? null
        : String(recipe.cover_image),
    is_generated_recipe: Boolean(recipe.is_generated_recipe),
    is_favorite: Boolean(recipe.is_favorite),
    memo: String(recipe.memo ?? ''),
    status: recipe.status,
    error_message:
      recipe.error_message === null || recipe.error_message === undefined
        ? null
        : String(recipe.error_message),
    created_at: String(recipe.created_at),
    updated_at: String(recipe.updated_at),
  };
}

export function normalizeChecklist(state: RecipeChecklistState): RecipeChecklistState {
  return {
    recipeId: String(state.recipeId),
    checkedIngredients: Array.from(
      new Set(Array.from(state.checkedIngredients ?? [], (n) => Number(n))),
    ).sort((a, b) => a - b),
    completedSteps: Array.from(
      new Set(Array.from(state.completedSteps ?? [], (n) => Number(n))),
    ).sort((a, b) => a - b),
  };
}

function createMemoryStorage(): RecipeStorage {
  const recipes = new Map<string, Recipe>();
  const checklists = new Map<string, RecipeChecklistState>();
  let lastSyncedAt: string | null = null;

  return {
    async getAllRecipes() {
      return sortByUpdatedDesc(Array.from(recipes.values(), cloneRecipe));
    },
    async getRecipe(id) {
      const found = recipes.get(id);
      return found ? cloneRecipe(found) : null;
    },
    async upsertRecipes(items) {
      for (const item of items) {
        recipes.set(item.id, cloneRecipe(item));
      }
    },
    async upsertRecipe(item) {
      recipes.set(item.id, cloneRecipe(item));
    },
    async replaceRecipes(items) {
      const cloned = items.map(cloneRecipe);
      const keepIds = new Set(cloned.map((r) => r.id));
      recipes.clear();
      for (const item of cloned) {
        recipes.set(item.id, item);
      }
      for (const key of checklists.keys()) {
        if (!keepIds.has(key)) {
          checklists.delete(key);
        }
      }
    },
    async deleteRecipe(id) {
      recipes.delete(id);
      checklists.delete(id);
    },
    async getLastSyncedAt() {
      return lastSyncedAt;
    },
    async setLastSyncedAt(isoTimestamp) {
      lastSyncedAt = isoTimestamp;
    },
    async getChecklist(recipeId) {
      const found = checklists.get(recipeId);
      return found
        ? normalizeChecklist(found)
        : { recipeId, checkedIngredients: [], completedSteps: [] };
    },
    async saveChecklist(state) {
      checklists.set(state.recipeId, normalizeChecklist(state));
    },
    async clearAll() {
      recipes.clear();
      checklists.clear();
      lastSyncedAt = null;
    },
    isUsingFallback() {
      return true;
    },
  };
}

function openIndexedDb(dbName: string): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = globalThis.indexedDB.open(dbName, DB_VERSION);

    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(STORE_RECIPES)) {
        db.createObjectStore(STORE_RECIPES, { keyPath: 'id' });
      }
      if (!db.objectStoreNames.contains(STORE_META)) {
        db.createObjectStore(STORE_META, { keyPath: 'key' });
      }
      if (!db.objectStoreNames.contains(STORE_CHECKLIST)) {
        db.createObjectStore(STORE_CHECKLIST, { keyPath: 'recipeId' });
      }
    };

    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error ?? new Error('Failed to open IndexedDB'));
    request.onblocked = () => reject(new Error('IndexedDB open blocked'));
  });
}

function requestToPromise<T>(request: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error ?? new Error('IndexedDB request failed'));
  });
}

function txDone(tx: IDBTransaction): Promise<void> {
  return new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error ?? new Error('IndexedDB transaction failed'));
    tx.onabort = () => reject(tx.error ?? new Error('IndexedDB transaction aborted'));
  });
}

export function createStorage(options: CreateStorageOptions = {}): RecipeStorage {
  const memoryFallback = createMemoryStorage();
  const dbName = options.dbName ?? DEFAULT_DB_NAME;

  if (options.forceMemory || typeof globalThis.indexedDB === 'undefined') {
    return memoryFallback;
  }

  let dbPromise: Promise<IDBDatabase | null> | null = null;
  let usingFallback = false;

  async function getDb(): Promise<IDBDatabase | null> {
    if (usingFallback) {
      return null;
    }
    if (!dbPromise) {
      dbPromise = openIndexedDb(dbName).catch(() => {
        usingFallback = true;
        return null;
      });
    }
    return dbPromise;
  }

  async function withDb<T>(
    runDb: (db: IDBDatabase) => Promise<T>,
    runFallback: () => Promise<T>,
  ): Promise<T> {
    const db = await getDb();
    if (!db) {
      return runFallback();
    }
    try {
      return await runDb(db);
    } catch {
      usingFallback = true;
      return runFallback();
    }
  }

  return {
    getAllRecipes() {
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_RECIPES, 'readonly');
          const rows = await requestToPromise<Recipe[]>(tx.objectStore(STORE_RECIPES).getAll());
          return sortByUpdatedDesc(rows.map(cloneRecipe));
        },
        () => memoryFallback.getAllRecipes(),
      );
    },

    getRecipe(id) {
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_RECIPES, 'readonly');
          const row = await requestToPromise<Recipe | undefined>(
            tx.objectStore(STORE_RECIPES).get(id),
          );
          return row ? cloneRecipe(row) : null;
        },
        () => memoryFallback.getRecipe(id),
      );
    },

    upsertRecipes(items) {
      const cloned = items.map(cloneRecipe);
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_RECIPES, 'readwrite');
          const store = tx.objectStore(STORE_RECIPES);
          for (const item of cloned) {
            store.put(item);
          }
          await txDone(tx);
        },
        () => memoryFallback.upsertRecipes(cloned),
      );
    },

    upsertRecipe(item) {
      const cloned = cloneRecipe(item);
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_RECIPES, 'readwrite');
          tx.objectStore(STORE_RECIPES).put(cloned);
          await txDone(tx);
        },
        () => memoryFallback.upsertRecipe(cloned),
      );
    },

    replaceRecipes(items) {
      const cloned = items.map(cloneRecipe);
      const keepIds = new Set(cloned.map((r) => r.id));
      return withDb(
        async (db) => {
          const tx = db.transaction([STORE_RECIPES, STORE_CHECKLIST], 'readwrite');
          const recipeStore = tx.objectStore(STORE_RECIPES);
          const checklistStore = tx.objectStore(STORE_CHECKLIST);
          recipeStore.clear();
          for (const item of cloned) {
            recipeStore.put(item);
          }
          const existingChecklistKeys = await requestToPromise<IDBValidKey[]>(
            checklistStore.getAllKeys(),
          );
          for (const key of existingChecklistKeys) {
            if (typeof key === 'string' && !keepIds.has(key)) {
              checklistStore.delete(key);
            }
          }
          await txDone(tx);
        },
        () => memoryFallback.replaceRecipes(cloned),
      );
    },

    deleteRecipe(id) {
      return withDb(
        async (db) => {
          const tx = db.transaction([STORE_RECIPES, STORE_CHECKLIST], 'readwrite');
          tx.objectStore(STORE_RECIPES).delete(id);
          tx.objectStore(STORE_CHECKLIST).delete(id);
          await txDone(tx);
        },
        () => memoryFallback.deleteRecipe(id),
      );
    },

    getLastSyncedAt() {
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_META, 'readonly');
          const row = await requestToPromise<{ key: string; value: string } | undefined>(
            tx.objectStore(STORE_META).get(META_LAST_SYNCED_KEY),
          );
          return row?.value ?? null;
        },
        () => memoryFallback.getLastSyncedAt(),
      );
    },

    setLastSyncedAt(isoTimestamp) {
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_META, 'readwrite');
          tx.objectStore(STORE_META).put({ key: META_LAST_SYNCED_KEY, value: isoTimestamp });
          await txDone(tx);
        },
        () => memoryFallback.setLastSyncedAt(isoTimestamp),
      );
    },

    getChecklist(recipeId) {
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_CHECKLIST, 'readonly');
          const row = await requestToPromise<RecipeChecklistState | undefined>(
            tx.objectStore(STORE_CHECKLIST).get(recipeId),
          );
          return row
            ? normalizeChecklist(row)
            : { recipeId, checkedIngredients: [], completedSteps: [] };
        },
        () => memoryFallback.getChecklist(recipeId),
      );
    },

    saveChecklist(state) {
      const normalized = normalizeChecklist(state);
      return withDb(
        async (db) => {
          const tx = db.transaction(STORE_CHECKLIST, 'readwrite');
          tx.objectStore(STORE_CHECKLIST).put(normalized);
          await txDone(tx);
        },
        () => memoryFallback.saveChecklist(normalized),
      );
    },

    clearAll() {
      return withDb(
        async (db) => {
          const tx = db.transaction([STORE_RECIPES, STORE_META, STORE_CHECKLIST], 'readwrite');
          tx.objectStore(STORE_RECIPES).clear();
          tx.objectStore(STORE_META).clear();
          tx.objectStore(STORE_CHECKLIST).clear();
          await txDone(tx);
        },
        () => memoryFallback.clearAll(),
      );
    },

    isUsingFallback() {
      return usingFallback;
    },
  };
}
