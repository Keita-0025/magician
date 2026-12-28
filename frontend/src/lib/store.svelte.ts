import {
  ApiError,
  deleteRecipe as apiDeleteRecipe,
  fetchRecipe as apiFetchRecipe,
  fetchRecipes as apiFetchRecipes,
  ingestRecipe as apiIngestRecipe,
  updateRecipe as apiUpdateRecipe,
} from './api';
import { DEMO_RECIPES, createDemoRecipeFromIngest } from './demoData';
import { extractTags, filterRecipes } from './filter';
import { getSafeCoverImage } from './imageCompress';
import {
  cloneRecipe,
  createStorage,
  normalizeChecklist,
  type RecipeStorage,
} from './storage';
import {
  MAX_COOK_TIME_MINUTES,
  type IngestRecipeRequest,
  type Recipe,
  type RecipeChecklistState,
  type TagCount,
  type UpdateRecipeRequest,
} from './types';

export type SyncState = 'idle' | 'syncing' | 'online' | 'demo' | 'offline';

const DEMO_OWNER_ID = 'demo-user';

function parseRecipeIdFromHash(hash: string): string | null {
  const match = hash.match(/^#\/recipes\/([^/?#]+)/);
  if (!match) return null;
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return match[1];
  }
}

function sortByUpdatedDesc(items: readonly Recipe[]): Recipe[] {
  return [...items].sort((a, b) => b.updated_at.localeCompare(a.updated_at));
}

function stripDemoRecipes(items: readonly Recipe[]): Recipe[] {
  return items.filter((r) => r.owner_id !== DEMO_OWNER_ID);
}

function mergeRecipeList(current: readonly Recipe[], incoming: readonly Recipe[]): Recipe[] {
  const map = new Map<string, Recipe>();
  for (const item of current) {
    map.set(item.id, item);
  }
  for (const item of incoming) {
    map.set(item.id, item);
  }
  return sortByUpdatedDesc(Array.from(map.values()));
}

function toPlainRecipe(recipe: Recipe): Recipe {
  return cloneRecipe($state.snapshot(recipe) as Recipe);
}

function toPlainChecklist(state: RecipeChecklistState): RecipeChecklistState {
  return normalizeChecklist($state.snapshot(state) as RecipeChecklistState);
}

export class RecipeStore {
  recipes = $state<Recipe[]>([]);
  selectedRecipeId = $state<string | null>(null);
  query = $state('');
  activeTag = $state<string | null>(null);
  favoritesOnly = $state(false);
  syncState = $state<SyncState>('idle');
  lastSyncedAt = $state<string | null>(null);
  booted = $state(false);
  loadingDetail = $state(false);
  toastMessage = $state<string | null>(null);
  checklist = $state<RecipeChecklistState>({
    recipeId: '',
    checkedIngredients: [],
    completedSteps: [],
  });

  filteredRecipes = $derived<Recipe[]>(
    filterRecipes(this.recipes, {
      query: this.query,
      tag: this.activeTag,
      favoritesOnly: this.favoritesOnly,
    }),
  );

  tags = $derived<TagCount[]>(extractTags(this.recipes));

  selectedRecipe = $derived<Recipe | null>(
    this.selectedRecipeId
      ? (this.recipes.find((recipe) => recipe.id === this.selectedRecipeId) ?? null)
      : null,
  );

  hasPendingRecipes = $derived<boolean>(
    this.recipes.some(
      (recipe) => recipe.status === 'processing' || recipe.status === 'enriching',
    ),
  );

  isDemoMode = $derived<boolean>(this.syncState === 'demo');

  private storage: RecipeStorage;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private toastTimer: ReturnType<typeof setTimeout> | null = null;
  private initialized = false;
  private syncingPromise: Promise<void> | null = null;
  private detailRequestSeq = 0;
  private checklistRequestSeq = 0;
  private recipeMutationSeq = new Map<string, number>();

  constructor(storage: RecipeStorage = createStorage()) {
    this.storage = storage;
  }

  private bumpMutationSeq(id: string): number {
    const next = (this.recipeMutationSeq.get(id) ?? 0) + 1;
    this.recipeMutationSeq.set(id, next);
    return next;
  }

  async init(): Promise<void> {
    if (this.initialized) return;
    this.initialized = true;

    if (typeof window !== 'undefined') {
      this.selectedRecipeId = parseRecipeIdFromHash(window.location.hash);
      window.addEventListener('hashchange', this.handleHashChange);
    }

    // 1. Instant boot from IndexedDB cache (0ms perceived load), ignoring any legacy demo items.
    const [rawCached, syncedAt] = await Promise.all([
      this.storage.getAllRecipes(),
      this.storage.getLastSyncedAt(),
    ]);
    const cached = stripDemoRecipes(rawCached);
    if (cached.length > 0) {
      this.recipes = cached;
    }
    this.lastSyncedAt = syncedAt;
    this.booted = true;

    const needsInitialDetailLookup = Boolean(this.selectedRecipeId && !this.selectedRecipe);
    if (needsInitialDetailLookup) {
      this.loadingDetail = true;
    }

    if (this.selectedRecipeId) {
      await this.loadChecklist(this.selectedRecipeId);
    }

    // 2. Full sync on boot so deletions on other devices are reconciled cleanly.
    await this.syncWithServer({ silent: false });

    // 3. If deep-linked recipe wasn't in initial batch, fetch it individually when online.
    if (this.selectedRecipeId && !this.selectedRecipe && this.syncState === 'online') {
      await this.fetchSingleRecipe(this.selectedRecipeId);
    } else if (needsInitialDetailLookup && this.detailRequestSeq === 0) {
      this.loadingDetail = false;
    }
  }

  destroy(): void {
    if (typeof window !== 'undefined') {
      window.removeEventListener('hashchange', this.handleHashChange);
    }
    this.stopPolling();
    if (this.toastTimer) {
      clearTimeout(this.toastTimer);
      this.toastTimer = null;
    }
  }

  private handleHashChange = (): void => {
    if (typeof window === 'undefined') return;
    const nextId = parseRecipeIdFromHash(window.location.hash);
    if (nextId !== this.selectedRecipeId) {
      this.selectedRecipeId = nextId;
      if (nextId) {
        void this.loadChecklist(nextId);
        if (this.syncState === 'online') {
          void this.fetchSingleRecipe(nextId);
        }
      } else {
        this.detailRequestSeq += 1;
        this.checklistRequestSeq += 1;
        this.loadingDetail = false;
      }
      window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
    }
  };

  navigateToList(): void {
    this.selectedRecipeId = null;
    this.detailRequestSeq += 1;
    this.checklistRequestSeq += 1;
    this.loadingDetail = false;
    if (typeof window !== 'undefined' && window.location.hash !== '#/') {
      window.location.hash = '#/';
    }
  }

  navigateToRecipe(id: string): void {
    this.selectedRecipeId = id;
    void this.loadChecklist(id);
    if (typeof window !== 'undefined') {
      const targetHash = `#/recipes/${encodeURIComponent(id)}`;
      if (window.location.hash !== targetHash) {
        window.location.hash = targetHash;
      }
      window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
    }
    if (this.syncState === 'online') {
      void this.fetchSingleRecipe(id);
    }
  }

  showToast(message: string): void {
    this.toastMessage = message;
    if (this.toastTimer) {
      clearTimeout(this.toastTimer);
    }
    this.toastTimer = setTimeout(() => {
      this.toastMessage = null;
      this.toastTimer = null;
    }, 2600);
  }

  async syncWithServer(options: { silent?: boolean } = {}): Promise<void> {
    if (this.syncingPromise) {
      return this.syncingPromise;
    }

    const run = async () => {
      const previousState = this.syncState;
      const isFirstOnlineAfterDemo = previousState === 'demo' || this.isOnlyDemoData();
      const isFullSync = !options.silent || !this.lastSyncedAt || isFirstOnlineAfterDemo;

      if (!options.silent) {
        this.syncState = 'syncing';
      }

      try {
        const since = isFullSync ? null : this.lastSyncedAt;
        const response = await apiFetchRecipes(since);
        const plainIncoming = stripDemoRecipes(response.recipes).map(cloneRecipe);

        if (isFullSync) {
          await this.storage.replaceRecipes(plainIncoming);
          await this.storage.setLastSyncedAt(response.server_time);
          this.recipes = sortByUpdatedDesc(plainIncoming);
        } else {
          const currentReal = stripDemoRecipes(this.recipes).map(toPlainRecipe);
          const merged = mergeRecipeList(currentReal, plainIncoming);
          if (plainIncoming.length > 0) {
            await this.storage.upsertRecipes(plainIncoming);
          }
          await this.storage.setLastSyncedAt(response.server_time);
          this.recipes = merged;
        }

        this.lastSyncedAt = response.server_time;
        this.syncState = 'online';
        this.updatePolling();
      } catch {
        this.stopPolling();
        if (this.recipes.length === 0) {
          // Keep demo recipes strictly in memory; never persist demo data to IndexedDB.
          this.recipes = sortByUpdatedDesc(DEMO_RECIPES.map(cloneRecipe));
          this.syncState = 'demo';
        } else if (previousState === 'demo' || this.isOnlyDemoData()) {
          this.syncState = 'demo';
        } else {
          this.syncState = 'offline';
        }
      }
    };

    this.syncingPromise = run().finally(() => {
      this.syncingPromise = null;
    });
    return this.syncingPromise;
  }

  private isOnlyDemoData(): boolean {
    return (
      this.recipes.length > 0 &&
      this.recipes.every((r) => r.owner_id === DEMO_OWNER_ID)
    );
  }

  private async fetchSingleRecipe(id: string): Promise<void> {
    const seq = ++this.detailRequestSeq;
    const isCurrent = () => this.detailRequestSeq === seq && this.selectedRecipeId === id;

    this.loadingDetail = !this.recipes.some((r) => r.id === id);
    try {
      const fresh = await apiFetchRecipe(id);
      const plainFresh = cloneRecipe(fresh);
      const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
      this.recipes = mergeRecipeList(nonDemo, [plainFresh]);
      await this.storage.upsertRecipe(plainFresh);
      this.updatePolling();
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) {
        this.recipes = this.recipes.filter((r) => r.id !== id);
        await this.storage.deleteRecipe(id);
        this.updatePolling();
      }
      // Keep cached recipe for transient network errors.
    } finally {
      if (isCurrent()) {
        this.loadingDetail = false;
      }
    }
  }

  private updatePolling(): void {
    if (this.syncState === 'online' && this.hasPendingRecipes) {
      if (!this.pollTimer) {
        this.pollTimer = setInterval(() => {
          if (this.syncState === 'online' && this.hasPendingRecipes) {
            void this.syncWithServer({ silent: true });
          } else {
            this.stopPolling();
          }
        }, 3000);
      }
    } else {
      this.stopPolling();
    }
  }

  private stopPolling(): void {
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  async toggleFavorite(id: string): Promise<void> {
    const target = this.recipes.find((r) => r.id === id);
    if (!target) return;

    const seq = this.bumpMutationSeq(id);
    const plainTarget = toPlainRecipe(target);
    const nextFavorite = !plainTarget.is_favorite;
    const optimistic: Recipe = {
      ...plainTarget,
      is_favorite: nextFavorite,
      updated_at: new Date().toISOString(),
    };
    this.recipes = mergeRecipeList(this.recipes, [optimistic]);

    if (this.syncState !== 'demo' && optimistic.owner_id !== DEMO_OWNER_ID) {
      await this.storage.upsertRecipe(optimistic);
    }

    if (this.syncState === 'online') {
      try {
        const saved = cloneRecipe(await apiUpdateRecipe(id, { is_favorite: nextFavorite }));
        if (this.recipeMutationSeq.get(id) === seq) {
          this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
          await this.storage.upsertRecipe(saved);
        }
      } catch {
        if (this.recipeMutationSeq.get(id) === seq) {
          this.showToast('通信できなかったため端末内にのみ保存しました');
        }
      }
    }
  }

  async saveMemo(id: string, memo: string): Promise<boolean> {
    const target = this.recipes.find((r) => r.id === id);
    if (!target) return false;

    const seq = this.bumpMutationSeq(id);
    const plainTarget = toPlainRecipe(target);
    const optimistic: Recipe = {
      ...plainTarget,
      memo,
      updated_at: new Date().toISOString(),
    };
    this.recipes = mergeRecipeList(this.recipes, [optimistic]);

    if (this.syncState !== 'demo' && optimistic.owner_id !== DEMO_OWNER_ID) {
      await this.storage.upsertRecipe(optimistic);
    }

    if (this.syncState === 'online') {
      try {
        const saved = cloneRecipe(await apiUpdateRecipe(id, { memo }));
        if (this.recipeMutationSeq.get(id) === seq) {
          this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
          await this.storage.upsertRecipe(saved);
        }
      } catch {
        if (this.recipeMutationSeq.get(id) === seq) {
          this.showToast('メモを端末内に保存しました（オフライン）');
        }
      }
    }
    return true;
  }

  async updateRecipe(id: string, patch: UpdateRecipeRequest): Promise<Recipe> {
    const target = this.recipes.find((r) => r.id === id);
    if (!target) {
      throw new Error('対象のレシピが見つかりません');
    }

    if (patch.title !== undefined && patch.title.trim().length === 0) {
      throw new Error('料理名を入力してください');
    }
    if (patch.servings !== undefined && (!Number.isFinite(patch.servings) || patch.servings <= 0)) {
      throw new Error('人数は0より大きい数値を入力してください');
    }
    if (
      patch.cook_time_minutes !== undefined &&
      patch.cook_time_minutes !== null &&
      (!Number.isInteger(patch.cook_time_minutes) ||
        patch.cook_time_minutes < 0 ||
        patch.cook_time_minutes > MAX_COOK_TIME_MINUTES)
    ) {
      throw new Error('調理時間は0以上の有効な整数（分）で入力してください');
    }
    let validatedCoverImage: string | null | undefined = undefined;
    if (patch.cover_image !== undefined) {
      if (patch.cover_image === null) {
        validatedCoverImage = null;
      } else {
        const safe = getSafeCoverImage(patch.cover_image);
        if (!safe) {
          throw new Error('カバー写真の形式またはサイズが不正です');
        }
        validatedCoverImage = safe;
      }
    }

    const previous = toPlainRecipe(target);
    const isDemo = this.syncState === 'demo' || previous.owner_id === DEMO_OWNER_ID;
    if (!isDemo && this.syncState === 'offline') {
      throw new Error(
        'オフライン中はレシピをサーバーへ保存できません。接続が戻ってから再度お試しください。',
      );
    }

    const seq = this.bumpMutationSeq(id);
    const normalizedTags =
      patch.tags !== undefined
        ? Array.from(new Set(patch.tags.map((t) => t.trim()).filter(Boolean)))
        : previous.tags;
    const normalizedIngredients =
      patch.ingredients !== undefined
        ? patch.ingredients
            .map((ing) => ({
              name: ing.name.trim(),
              amount: ing.amount,
              unit: ing.unit.trim(),
              note: ing.note?.trim() || null,
              group: ing.group?.trim() || null,
            }))
            .filter((ing) => ing.name.length > 0)
        : previous.ingredients;
    const normalizedSteps =
      patch.steps !== undefined
        ? patch.steps
            .map((step) => ({
              order: 0,
              instruction: step.instruction.trim(),
              tip: step.tip?.trim() || null,
            }))
            .filter((step) => step.instruction.length > 0)
            .map((step, idx) => ({ ...step, order: idx + 1 }))
        : previous.steps;

    const cleanPatch: UpdateRecipeRequest = {
      ...patch,
      ...(patch.title !== undefined ? { title: patch.title.trim() } : {}),
      ...(patch.summary !== undefined ? { summary: patch.summary.trim() } : {}),
      ...(patch.tags !== undefined ? { tags: normalizedTags } : {}),
      ...(patch.ingredients !== undefined ? { ingredients: normalizedIngredients } : {}),
      ...(patch.steps !== undefined ? { steps: normalizedSteps } : {}),
      ...(validatedCoverImage !== undefined ? { cover_image: validatedCoverImage } : {}),
    };

    const optimistic: Recipe = cloneRecipe({
      ...previous,
      title: cleanPatch.title ?? previous.title,
      summary: cleanPatch.summary ?? previous.summary,
      servings: cleanPatch.servings ?? previous.servings,
      cook_time_minutes:
        cleanPatch.cook_time_minutes !== undefined
          ? cleanPatch.cook_time_minutes
          : previous.cook_time_minutes,
      tags: normalizedTags,
      ingredients: normalizedIngredients,
      steps: normalizedSteps,
      is_favorite: cleanPatch.is_favorite ?? previous.is_favorite,
      memo: cleanPatch.memo ?? previous.memo,
      cover_image:
        validatedCoverImage !== undefined ? validatedCoverImage : previous.cover_image,
      updated_at: new Date().toISOString(),
    });

    this.recipes = mergeRecipeList(this.recipes, [optimistic]);

    const resetEditedChecklists = async () => {
      if (patch.ingredients !== undefined) {
        await this.resetIngredientChecks(id);
      }
      if (patch.steps !== undefined) {
        await this.resetStepCompletes(id);
      }
    };

    if (isDemo) {
      await resetEditedChecklists();
      this.showToast('レシピを保存しました');
      return optimistic;
    }

    await this.storage.upsertRecipe(optimistic);

    try {
      const saved = cloneRecipe(await apiUpdateRecipe(id, cleanPatch));
      if (this.recipeMutationSeq.get(id) === seq) {
        const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
        this.recipes = mergeRecipeList(nonDemo, [saved]);
        await this.storage.upsertRecipe(saved);
        await resetEditedChecklists();
        this.syncState = 'online';
        this.updatePolling();
        this.showToast('レシピを保存しました');
      }
      return saved;
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) {
        this.bumpMutationSeq(id);
        this.recipes = this.recipes.filter((r) => r.id !== id);
        await this.storage.deleteRecipe(id);
        if (this.selectedRecipeId === id) {
          this.navigateToList();
        }
        this.updatePolling();
        this.showToast('このレシピはすでに削除されています');
      } else if (this.recipeMutationSeq.get(id) === seq) {
        const currentWithoutId = this.recipes.filter((r) => r.id !== id).map(toPlainRecipe);
        this.recipes = mergeRecipeList(currentWithoutId, [previous]);
        await this.storage.upsertRecipe(previous);
        this.showToast('レシピの保存に失敗しました');
      }
      throw err;
    }
  }

  async removeRecipe(id: string): Promise<void> {
    if (this.syncState === 'online') {
      try {
        await apiDeleteRecipe(id);
      } catch (err) {
        if (!(err instanceof ApiError && err.status === 404)) {
          this.showToast('サーバーから削除できませんでした');
          return;
        }
        // Treat 404 as already deleted on the server and clean up locally.
      }
    }

    this.bumpMutationSeq(id);
    this.recipes = this.recipes.filter((r) => r.id !== id);
    await this.storage.deleteRecipe(id);
    if (this.selectedRecipeId === id) {
      this.navigateToList();
    }
    this.updatePolling();
    this.showToast('レシピを削除しました');
  }

  async submitIngest(payload: IngestRecipeRequest): Promise<Recipe> {
    if (this.syncState === 'demo') {
      const localRecipe = createDemoRecipeFromIngest(payload);
      this.recipes = mergeRecipeList(this.recipes, [localRecipe]);
      this.showToast('デモモードでレシピを追加しました');
      return localRecipe;
    }

    if (this.syncState === 'offline') {
      throw new Error(
        'オフライン中はレシピをサーバーへ送信できません。接続が戻ってから再度お試しください。',
      );
    }

    const created = cloneRecipe(await apiIngestRecipe(payload));
    const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
    this.recipes = mergeRecipeList(nonDemo, [created]);
    await this.storage.upsertRecipe(created);
    this.syncState = 'online';
    this.updatePolling();
    this.showToast('レシピの取り込みを開始しました');
    return created;
  }

  async loadChecklist(recipeId: string): Promise<void> {
    const seq = ++this.checklistRequestSeq;
    const loaded = await this.storage.getChecklist(recipeId);
    if (this.checklistRequestSeq === seq && this.selectedRecipeId === recipeId) {
      this.checklist = loaded;
    }
  }

  private async updateChecklist(
    recipeId: string,
    mutate: (current: RecipeChecklistState) => RecipeChecklistState,
  ): Promise<void> {
    const seq = ++this.checklistRequestSeq;
    const current =
      this.checklist.recipeId === recipeId
        ? toPlainChecklist(this.checklist)
        : await this.storage.getChecklist(recipeId);
    const updated = normalizeChecklist(mutate({ ...current, recipeId }));
    if (this.checklistRequestSeq === seq && this.selectedRecipeId === recipeId) {
      this.checklist = updated;
    }
    await this.storage.saveChecklist(updated);
  }

  toggleIngredientCheck(recipeId: string, index: number): Promise<void> {
    return this.updateChecklist(recipeId, (c) => ({
      ...c,
      checkedIngredients: c.checkedIngredients.includes(index)
        ? c.checkedIngredients.filter((i) => i !== index)
        : [...c.checkedIngredients, index],
    }));
  }

  resetIngredientChecks(recipeId: string): Promise<void> {
    return this.updateChecklist(recipeId, (c) => ({ ...c, checkedIngredients: [] }));
  }

  toggleStepComplete(recipeId: string, order: number): Promise<void> {
    return this.updateChecklist(recipeId, (c) => ({
      ...c,
      completedSteps: c.completedSteps.includes(order)
        ? c.completedSteps.filter((i) => i !== order)
        : [...c.completedSteps, order],
    }));
  }

  resetStepCompletes(recipeId: string): Promise<void> {
    return this.updateChecklist(recipeId, (c) => ({ ...c, completedSteps: [] }));
  }
}

export const recipeStore = new RecipeStore();
