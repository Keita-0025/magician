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
import { isSafeCoverImageUrl } from './imageCompress';
import {
  cloneRecipe,
  createStorage,
  normalizeChecklist,
  type RecipeStorage,
} from './storage';
import type {
  Ingredient,
  IngestRecipeRequest,
  Recipe,
  RecipeChecklistState,
  RecipeStep,
  TagCount,
  UpdateRecipeRequest,
} from './types';

export type SyncState = 'idle' | 'syncing' | 'online' | 'demo' | 'offline';

const DEMO_OWNER_ID = 'demo-user';
const MAX_COOK_TIME_MINUTES = 2_147_483_647;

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

function buildNormalizedUpdatePatch(patch: UpdateRecipeRequest): UpdateRecipeRequest | null {
  const normalized: UpdateRecipeRequest = {};

  if ('title' in patch && patch.title !== undefined) {
    const title = String(patch.title).trim();
    if (!title) return null;
    normalized.title = title;
  }

  if ('summary' in patch && patch.summary !== undefined) {
    normalized.summary = String(patch.summary).trim();
  }

  if ('servings' in patch && patch.servings !== undefined) {
    const servings = Number(patch.servings);
    if (!Number.isFinite(servings) || servings <= 0) return null;
    normalized.servings = servings;
  }

  if ('cook_time_minutes' in patch && patch.cook_time_minutes !== undefined) {
    if (patch.cook_time_minutes === null) {
      normalized.cook_time_minutes = null;
    } else {
      const minutes = Number(patch.cook_time_minutes);
      if (!Number.isInteger(minutes) || minutes < 0 || minutes > MAX_COOK_TIME_MINUTES) {
        return null;
      }
      normalized.cook_time_minutes = minutes;
    }
  }

  if ('tags' in patch && patch.tags !== undefined) {
    const seen = new Set<string>();
    const cleanedTags: string[] = [];
    for (const rawTag of patch.tags) {
      const tag = String(rawTag).trim();
      if (tag && !seen.has(tag)) {
        seen.add(tag);
        cleanedTags.push(tag);
      }
    }
    normalized.tags = cleanedTags;
  }

  if ('ingredients' in patch && patch.ingredients !== undefined) {
    const cleanedIngredients: Ingredient[] = [];
    for (const item of patch.ingredients) {
      const rawAmount = item.amount;
      let parsedAmount: number | null;
      if (rawAmount === null || rawAmount === undefined) {
        parsedAmount = null;
      } else {
        const numericAmount = Number(rawAmount);
        if (!Number.isFinite(numericAmount) || numericAmount < 0) {
          return null;
        }
        parsedAmount = numericAmount;
      }

      const name = String(item.name ?? '').trim();
      if (name.length === 0) {
        continue;
      }

      const noteText =
        item.note === null || item.note === undefined ? null : String(item.note).trim() || null;
      const groupText =
        item.group === null || item.group === undefined
          ? null
          : String(item.group).trim() || null;

      cleanedIngredients.push({
        name,
        amount: parsedAmount,
        unit: String(item.unit ?? '').trim(),
        note: noteText,
        group: groupText,
      });
    }
    normalized.ingredients = cleanedIngredients;
  }

  if ('steps' in patch && patch.steps !== undefined) {
    const cleanedSteps: RecipeStep[] = patch.steps
      .map((step) => {
        const tipText =
          step.tip === null || step.tip === undefined ? null : String(step.tip).trim() || null;
        return {
          order: Number(step.order),
          instruction: String(step.instruction ?? '').trim(),
          tip: tipText,
        };
      })
      .filter((step) => step.instruction.length > 0)
      .map((step, index) => ({
        ...step,
        order: index + 1,
      }));
    normalized.steps = cleanedSteps;
  }

  if ('cover_image' in patch && patch.cover_image !== undefined) {
    if (patch.cover_image === null) {
      normalized.cover_image = null;
    } else {
      const trimmed = String(patch.cover_image).trim();
      if (!trimmed) {
        normalized.cover_image = null;
      } else if (!isSafeCoverImageUrl(trimmed)) {
        return null;
      } else {
        normalized.cover_image = trimmed;
      }
    }
  }

  if ('is_favorite' in patch && patch.is_favorite !== undefined) {
    normalized.is_favorite = Boolean(patch.is_favorite);
  }

  if ('memo' in patch && patch.memo !== undefined) {
    normalized.memo = String(patch.memo);
  }

  return normalized;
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

  private bumpRecipeMutation(id: string): number {
    const next = (this.recipeMutationSeq.get(id) ?? 0) + 1;
    this.recipeMutationSeq.set(id, next);
    return next;
  }

  private isLatestRecipeMutation(id: string, seq: number): boolean {
    return this.recipeMutationSeq.get(id) === seq;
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
          const affectedIds = new Set<string>(this.recipeMutationSeq.keys());
          for (const item of this.recipes) {
            affectedIds.add(item.id);
          }
          for (const item of plainIncoming) {
            affectedIds.add(item.id);
          }
          for (const affectedId of affectedIds) {
            this.bumpRecipeMutation(affectedId);
          }
          await this.storage.replaceRecipes(plainIncoming);
          await this.storage.setLastSyncedAt(response.server_time);
          this.recipes = sortByUpdatedDesc(plainIncoming);
        } else {
          for (const item of plainIncoming) {
            this.bumpRecipeMutation(item.id);
          }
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
    const mutationSeqAtStart = this.recipeMutationSeq.get(id) ?? 0;
    const isCurrent = () => this.detailRequestSeq === seq && this.selectedRecipeId === id;

    this.loadingDetail = !this.recipes.some((r) => r.id === id);
    try {
      const fresh = await apiFetchRecipe(id);
      if ((this.recipeMutationSeq.get(id) ?? 0) === mutationSeqAtStart) {
        const plainFresh = cloneRecipe(fresh);
        this.bumpRecipeMutation(id);
        const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
        this.recipes = mergeRecipeList(nonDemo, [plainFresh]);
        await this.storage.upsertRecipe(plainFresh);
        this.updatePolling();
      }
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) {
        this.bumpRecipeMutation(id);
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

    const seq = this.bumpRecipeMutation(id);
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
        if (this.isLatestRecipeMutation(id, seq)) {
          this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
          await this.storage.upsertRecipe(saved);
        }
      } catch {
        this.showToast('通信できなかったため端末内にのみ保存しました');
      }
    }
  }

  async saveMemo(id: string, memo: string): Promise<boolean> {
    const target = this.recipes.find((r) => r.id === id);
    if (!target) return false;

    const seq = this.bumpRecipeMutation(id);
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
        if (this.isLatestRecipeMutation(id, seq)) {
          this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
          await this.storage.upsertRecipe(saved);
        }
      } catch {
        this.showToast('メモを端末内に保存しました（オフライン）');
      }
    }
    return true;
  }

  async updateRecipe(id: string, patch: UpdateRecipeRequest): Promise<boolean> {
    const target = this.recipes.find((r) => r.id === id);
    if (!target) return false;

    const normalizedPatch = buildNormalizedUpdatePatch(patch);
    if (!normalizedPatch) return false;

    const previous = toPlainRecipe(target);

    if (this.syncState === 'demo' || previous.owner_id === DEMO_OWNER_ID) {
      this.bumpRecipeMutation(id);
      const optimistic = cloneRecipe({
        ...previous,
        ...normalizedPatch,
        updated_at: new Date().toISOString(),
      });
      this.recipes = mergeRecipeList(this.recipes, [optimistic]);
      this.showToast('レシピを保存しました（デモ）');
      return true;
    }

    if (this.syncState === 'offline') {
      this.showToast('オフラインのためレシピを保存できませんでした');
      return false;
    }

    const seq = this.bumpRecipeMutation(id);
    const optimistic = cloneRecipe({
      ...previous,
      ...normalizedPatch,
      updated_at: new Date().toISOString(),
    });

    this.recipes = mergeRecipeList(this.recipes, [optimistic]);
    await this.storage.upsertRecipe(optimistic);

    try {
      const saved = cloneRecipe(await apiUpdateRecipe(id, normalizedPatch));
      if (this.isLatestRecipeMutation(id, seq)) {
        this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
        await this.storage.upsertRecipe(saved);
      }
      this.showToast('レシピを保存しました');
      return true;
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) {
        this.bumpRecipeMutation(id);
        this.recipes = this.recipes.filter((r) => r.id !== id);
        await this.storage.deleteRecipe(id);
        this.updatePolling();
        this.showToast('このレシピはすでに削除されています');
        return false;
      }
      if (this.isLatestRecipeMutation(id, seq) && this.recipes.some((r) => r.id === id)) {
        this.recipes = mergeRecipeList(this.recipes, [previous]);
        await this.storage.upsertRecipe(previous);
      }
      this.showToast('レシピの保存に失敗しました');
      return false;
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

    this.bumpRecipeMutation(id);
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
