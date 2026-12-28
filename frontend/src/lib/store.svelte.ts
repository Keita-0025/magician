import {
  ApiError,
  clearSessionToken,
  deleteRecipe as apiDeleteRecipe,
  fetchAuthStatus as apiFetchAuthStatus,
  fetchRecipe as apiFetchRecipe,
  fetchRecipes as apiFetchRecipes,
  getSessionToken,
  ingestRecipe as apiIngestRecipe,
  loginWithPasscode as apiLoginWithPasscode,
  setSessionToken,
  updateRecipe as apiUpdateRecipe,
} from './api';
import { DEMO_RECIPES, createDemoRecipeFromIngest } from './demoData';
import { extractTags, filterRecipes } from './filter';
import { getSafeCoverImage } from './imageCompress';
import {
  areIngredientsEqual,
  areStepsEqual,
  isRecipePending,
  normalizeIngredients,
  normalizeSteps,
} from './recipeEdit';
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

interface UnsyncedLocalFields {
  memo?: string;
  is_favorite?: boolean;
}

function parseFractionalNanos(iso: string): number {
  const match = iso.match(/\.(\d+)/);
  if (!match) return 0;
  return Number(match[1].slice(0, 9).padEnd(9, '0'));
}

function isTimestampNewer(candidate: string, baseline: string): boolean {
  const candidateMs = Date.parse(candidate);
  const baselineMs = Date.parse(baseline);
  if (Number.isFinite(candidateMs) && Number.isFinite(baselineMs)) {
    if (candidateMs !== baselineMs) {
      return candidateMs > baselineMs;
    }
    const candidateSub = parseFractionalNanos(candidate);
    const baselineSub = parseFractionalNanos(baseline);
    if (candidateSub !== baselineSub) {
      return candidateSub > baselineSub;
    }
    return false;
  }
  return candidate.localeCompare(baseline) > 0;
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
  authRequired = $state(false);
  authenticated = $state(false);
  checkingAuth = $state(false);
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
    this.recipes.some((recipe) => isRecipePending(recipe.status)),
  );

  isDemoMode = $derived<boolean>(this.syncState === 'demo');

  isLocked = $derived<boolean>(this.authRequired && !this.authenticated);

  private storage: RecipeStorage;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private toastTimer: ReturnType<typeof setTimeout> | null = null;
  private initialized = false;
  private syncingPromise: Promise<void> | null = null;
  private authEpoch = 0;
  private storageClearPromise: Promise<void> | null = null;
  private detailRequestSeq = 0;
  private checklistRequestSeq = 0;
  private globalMutationSeq = 0;
  private globalSyncSeq = 0;
  private recipeMutationSeq = new Map<string, number>();
  private recipeSyncSeq = new Map<string, number>();
  private serverUpdatedAt = new Map<string, string>();
  private memoMutationSeq = new Map<string, number>();
  private favoriteMutationSeq = new Map<string, number>();
  private pendingMutations = new Map<string, number>();
  private deletedRecipeIds = new Set<string>();
  private unsyncedLocalFields = new Map<string, UnsyncedLocalFields>();
  private inflightLocalFields = new Map<string, UnsyncedLocalFields>();

  constructor(storage: RecipeStorage = createStorage()) {
    this.storage = storage;
  }

  private getMutationSeq(id: string): number {
    return this.recipeMutationSeq.get(id) ?? 0;
  }

  private getSyncSeq(id: string): number {
    return this.recipeSyncSeq.get(id) ?? 0;
  }

  private bumpSyncSeq(id: string): number {
    this.globalSyncSeq += 1;
    const next = this.getSyncSeq(id) + 1;
    this.recipeSyncSeq.set(id, next);
    return next;
  }

  private recordServerUpdatedAt(id: string, updatedAt: string): void {
    const existing = this.serverUpdatedAt.get(id);
    if (!existing || isTimestampNewer(updatedAt, existing)) {
      this.serverUpdatedAt.set(id, updatedAt);
    }
  }

  private isOlderThanServer(id: string, candidateUpdatedAt: string): boolean {
    const latest = this.serverUpdatedAt.get(id);
    return Boolean(latest && isTimestampNewer(latest, candidateUpdatedAt));
  }

  private getMemoMutationSeq(id: string): number {
    return this.memoMutationSeq.get(id) ?? 0;
  }

  private bumpMemoMutationSeq(id: string): number {
    const next = this.getMemoMutationSeq(id) + 1;
    this.memoMutationSeq.set(id, next);
    return next;
  }

  private getFavoriteMutationSeq(id: string): number {
    return this.favoriteMutationSeq.get(id) ?? 0;
  }

  private bumpFavoriteMutationSeq(id: string): number {
    const next = this.getFavoriteMutationSeq(id) + 1;
    this.favoriteMutationSeq.set(id, next);
    return next;
  }

  private setFieldEntry(
    map: Map<string, UnsyncedLocalFields>,
    id: string,
    fields: UnsyncedLocalFields,
  ): void {
    const current = map.get(id) ?? {};
    const next: UnsyncedLocalFields = {
      ...current,
      ...(fields.memo !== undefined ? { memo: fields.memo } : {}),
      ...(fields.is_favorite !== undefined ? { is_favorite: fields.is_favorite } : {}),
    };
    if (next.memo === undefined && next.is_favorite === undefined) {
      map.delete(id);
    } else {
      map.set(id, next);
    }
  }

  private clearFieldEntry(
    map: Map<string, UnsyncedLocalFields>,
    id: string,
    field: keyof UnsyncedLocalFields,
  ): void {
    const current = map.get(id);
    if (!current || current[field] === undefined) return;
    const next: UnsyncedLocalFields = { ...current };
    delete next[field];
    if (next.memo === undefined && next.is_favorite === undefined) {
      map.delete(id);
    } else {
      map.set(id, next);
    }
  }

  private recordUnsyncedLocalFields(id: string, fields: UnsyncedLocalFields): void {
    this.setFieldEntry(this.unsyncedLocalFields, id, fields);
  }

  private clearUnsyncedLocalField(id: string, field: keyof UnsyncedLocalFields): void {
    this.clearFieldEntry(this.unsyncedLocalFields, id, field);
  }

  private setInflightLocalFields(id: string, fields: UnsyncedLocalFields): void {
    this.setFieldEntry(this.inflightLocalFields, id, fields);
  }

  private clearInflightLocalField(id: string, field: keyof UnsyncedLocalFields): void {
    this.clearFieldEntry(this.inflightLocalFields, id, field);
  }

  private clearLocalFieldState(id: string): void {
    this.unsyncedLocalFields.delete(id);
    this.inflightLocalFields.delete(id);
    this.serverUpdatedAt.delete(id);
    this.bumpMemoMutationSeq(id);
    this.bumpFavoriteMutationSeq(id);
  }

  private clearChecklistIfSelected(id: string): void {
    if (this.checklist.recipeId === id) {
      this.checklistRequestSeq += 1;
      this.checklist = {
        recipeId: '',
        checkedIngredients: [],
        completedSteps: [],
      };
    }
  }

  private async purgeDeletedRecipe(
    id: string,
    options: { navigateToList?: boolean; toastMessage?: string } = {},
  ): Promise<void> {
    this.deletedRecipeIds.add(id);
    this.clearLocalFieldState(id);
    this.clearChecklistIfSelected(id);
    this.bumpMutationSeq(id);
    this.recipes = this.recipes.filter((r) => r.id !== id);
    await this.storage.deleteRecipe(id);
    if (options.navigateToList && this.selectedRecipeId === id) {
      this.navigateToList();
    }
    this.updatePolling();
    if (options.toastMessage) {
      this.showToast(options.toastMessage);
    }
  }

  private applyProtectedLocalFields(recipe: Recipe): Recipe {
    const unsynced = this.unsyncedLocalFields.get(recipe.id);
    const inflight = this.inflightLocalFields.get(recipe.id);
    const protectedMemo = inflight?.memo !== undefined ? inflight.memo : unsynced?.memo;
    const protectedFavorite =
      inflight?.is_favorite !== undefined ? inflight.is_favorite : unsynced?.is_favorite;
    if (protectedMemo === undefined && protectedFavorite === undefined) {
      return recipe;
    }
    return {
      ...recipe,
      ...(protectedMemo !== undefined ? { memo: protectedMemo } : {}),
      ...(protectedFavorite !== undefined ? { is_favorite: protectedFavorite } : {}),
    };
  }

  private hasPendingMutation(id: string): boolean {
    return (this.pendingMutations.get(id) ?? 0) > 0;
  }

  private bumpMutationSeq(id: string): number {
    this.globalMutationSeq += 1;
    const next = this.getMutationSeq(id) + 1;
    this.recipeMutationSeq.set(id, next);
    return next;
  }

  private beginMutation(id: string): number {
    this.pendingMutations.set(id, (this.pendingMutations.get(id) ?? 0) + 1);
    return this.bumpMutationSeq(id);
  }

  private endMutation(id: string): void {
    const current = this.pendingMutations.get(id) ?? 0;
    if (current <= 1) {
      this.pendingMutations.delete(id);
    } else {
      this.pendingMutations.set(id, current - 1);
    }
  }

  private clearToast(): void {
    if (this.toastTimer) {
      clearTimeout(this.toastTimer);
      this.toastTimer = null;
    }
    this.toastMessage = null;
  }

  private enqueueStorageClear(): Promise<void> {
    const prev = this.storageClearPromise ?? Promise.resolve();
    const next = prev
      .catch(() => {})
      .then(() => this.storage.clearAll())
      .finally(() => {
        if (this.storageClearPromise === next) {
          this.storageClearPromise = null;
        }
      });
    this.storageClearPromise = next;
    return next;
  }

  private resetSessionState(options: {
    clearStorage: boolean;
    navigateToList?: boolean;
  }): Promise<void> {
    this.authEpoch += 1;
    clearSessionToken();
    this.stopPolling();
    this.syncingPromise = null;
    this.detailRequestSeq += 1;
    this.checklistRequestSeq += 1;
    this.globalMutationSeq += 1;
    this.globalSyncSeq += 1;
    this.recipeMutationSeq.clear();
    this.recipeSyncSeq.clear();
    this.serverUpdatedAt.clear();
    this.memoMutationSeq.clear();
    this.favoriteMutationSeq.clear();
    this.pendingMutations.clear();
    this.deletedRecipeIds.clear();
    this.unsyncedLocalFields.clear();
    this.inflightLocalFields.clear();
    this.checklist = {
      recipeId: '',
      checkedIngredients: [],
      completedSteps: [],
    };
    this.authRequired = true;
    this.authenticated = false;
    this.checkingAuth = false;
    this.loadingDetail = false;
    this.recipes = [];
    this.lastSyncedAt = null;
    this.syncState = 'idle';
    this.clearToast();
    if (options.navigateToList) {
      this.navigateToList();
    }
    if (options.clearStorage) {
      return this.enqueueStorageClear();
    }
    return Promise.resolve();
  }

  private handleUnauthorized(): void {
    void this.resetSessionState({ clearStorage: true });
  }

  async login(passcode: string): Promise<void> {
    const res = await apiLoginWithPasscode(passcode);
    if (this.storageClearPromise) {
      await this.storageClearPromise;
    }
    this.authEpoch += 1;
    const epoch = this.authEpoch;

    if (res.token) {
      setSessionToken(res.token);
    } else if (!res.auth_required) {
      clearSessionToken();
    }
    this.authRequired = res.auth_required;
    this.authenticated = true;
    this.checkingAuth = false;
    this.booted = true;

    const needsDetailLookup = Boolean(this.selectedRecipeId);
    if (needsDetailLookup) {
      this.loadingDetail = true;
    }

    if (this.selectedRecipeId) {
      await this.loadChecklist(this.selectedRecipeId);
      if (this.authEpoch !== epoch || this.isLocked) return;
    }

    await this.syncWithServer({ silent: false });
    if (this.authEpoch !== epoch || this.isLocked) {
      throw new ApiError('認証に失敗しました', 401);
    }

    if (this.selectedRecipeId && !this.selectedRecipe && this.syncState === 'online') {
      await this.fetchSingleRecipe(this.selectedRecipeId);
    } else if (needsDetailLookup && this.detailRequestSeq === 0) {
      this.loadingDetail = false;
    }
  }

  async lock(): Promise<void> {
    await this.resetSessionState({ clearStorage: true, navigateToList: true });
  }

  async init(): Promise<void> {
    if (this.initialized) return;
    this.initialized = true;
    const epoch = this.authEpoch;

    if (typeof window !== 'undefined') {
      this.selectedRecipeId = parseRecipeIdFromHash(window.location.hash);
      window.addEventListener('hashchange', this.handleHashChange);
    }

    const hasStoredToken = getSessionToken().length > 0;
    this.checkingAuth = true;

    // 1. Preload IndexedDB cache & check auth status before exposing private recipes.
    const [rawCached, syncedAt] = await Promise.all([
      this.storage.getAllRecipes(),
      this.storage.getLastSyncedAt(),
    ]);
    if (this.authEpoch !== epoch) return;
    const cached = stripDemoRecipes(rawCached);

    let holdCachedUntilSync = false;
    try {
      const authStatus = await apiFetchAuthStatus();
      if (this.authEpoch !== epoch) return;
      this.authRequired = authStatus.auth_required;
      this.authenticated = !authStatus.auth_required || authStatus.authenticated;
      this.checkingAuth = false;

      if (authStatus.auth_required && !authStatus.authenticated) {
        await this.resetSessionState({ clearStorage: true });
        this.booted = true;
        return;
      }
    } catch (err) {
      if (this.authEpoch !== epoch) return;
      // Offline or backend without /api/auth/status: fall back to syncWithServer
      // which enforces 401 Lock Screen and preserves offline IndexedDB when genuinely offline.
      this.checkingAuth = false;
      if (err instanceof ApiError) {
        // Server responded with an HTTP error (e.g. 503/404): wait for syncWithServer
        // before exposing cached private recipes so a 401 never flashes stale data.
        holdCachedUntilSync = true;
      }
      if (hasStoredToken) {
        this.authRequired = true;
        this.authenticated = true;
      }
    }

    if (!holdCachedUntilSync && cached.length > 0) {
      this.recipes = cached;
    }
    this.lastSyncedAt = syncedAt;
    this.booted = true;

    const needsInitialDetailLookup = Boolean(this.selectedRecipeId && !this.selectedRecipe);
    if (needsInitialDetailLookup) {
      this.loadingDetail = true;
    }

    if (this.selectedRecipeId && !holdCachedUntilSync) {
      await this.loadChecklist(this.selectedRecipeId);
      if (this.authEpoch !== epoch || this.isLocked) return;
    }

    // 2. Full sync on boot so deletions on other devices are reconciled cleanly.
    await this.syncWithServer({ silent: false });
    if (this.authEpoch !== epoch || this.isLocked) return;

    if (this.selectedRecipeId && holdCachedUntilSync) {
      await this.loadChecklist(this.selectedRecipeId);
      if (this.authEpoch !== epoch || this.isLocked) return;
    }

    // 3. If deep-linked recipe wasn't in initial batch, fetch it individually when online.
    if (
      !this.isLocked &&
      this.selectedRecipeId &&
      !this.selectedRecipe &&
      this.syncState === 'online'
    ) {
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
    this.clearToast();
  }

  private handleHashChange = (): void => {
    if (typeof window === 'undefined') return;
    const nextId = parseRecipeIdFromHash(window.location.hash);
    if (nextId !== this.selectedRecipeId) {
      this.selectedRecipeId = nextId;
      if (nextId) {
        if (!this.isLocked && !this.checkingAuth) {
          void this.loadChecklist(nextId);
          if (this.syncState === 'online') {
            void this.fetchSingleRecipe(nextId);
          }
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

  navigateToRecipe(id: string, options: { skipFetch?: boolean } = {}): void {
    this.selectedRecipeId = id;
    if (!this.isLocked && !this.checkingAuth) {
      void this.loadChecklist(id);
    }
    if (typeof window !== 'undefined') {
      const targetHash = `#/recipes/${encodeURIComponent(id)}`;
      if (window.location.hash !== targetHash) {
        window.location.hash = targetHash;
      }
      window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
    }
    if (!options.skipFetch && !this.isLocked && !this.checkingAuth && this.syncState === 'online') {
      void this.fetchSingleRecipe(id);
    }
  }

  showToast(message: string): void {
    if (this.isLocked) return;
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
    if (this.isLocked) {
      return;
    }
    if (this.syncingPromise) {
      return this.syncingPromise;
    }

    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;

    const run = async () => {
      const previousState = this.syncState;
      const isFirstOnlineAfterDemo = previousState === 'demo' || this.isOnlyDemoData();
      const isFullSync = !options.silent || !this.lastSyncedAt || isFirstOnlineAfterDemo;
      const startSeqSnapshot = new Map(this.recipeMutationSeq);
      const startSyncSeqSnapshot = new Map(this.recipeSyncSeq);
      const pendingAtStart = new Set(this.pendingMutations.keys());
      const isProtected = (id: string): boolean =>
        pendingAtStart.has(id) ||
        this.hasPendingMutation(id) ||
        this.getMutationSeq(id) !== (startSeqSnapshot.get(id) ?? 0);
      const isStaleSyncIncoming = (item: Recipe): boolean =>
        this.getSyncSeq(item.id) !== (startSyncSeqSnapshot.get(item.id) ?? 0) ||
        this.isOlderThanServer(item.id, item.updated_at);

      if (!options.silent) {
        this.syncState = 'syncing';
      }

      try {
        const since = isFullSync ? null : this.lastSyncedAt;
        const response = await apiFetchRecipes(since);
        if (isStaleAuth()) return;
        const plainIncoming = stripDemoRecipes(response.recipes).map(cloneRecipe);

        if (isFullSync) {
          const reconcileFull = (): {
            list: Recipe[];
            skippedIncoming: boolean;
            syncedServerItems: Recipe[];
            removedServerIds: string[];
          } => {
            const currentRealById = new Map(
              stripDemoRecipes(this.recipes)
                .map(toPlainRecipe)
                .map((r) => [r.id, r] as const),
            );
            const reconciled: Recipe[] = [];
            const seen = new Set<string>();
            const syncedServerItems: Recipe[] = [];
            const removedServerIds: string[] = [];
            let skippedIncoming = false;

            for (const incoming of plainIncoming) {
              seen.add(incoming.id);
              if (isProtected(incoming.id) || isStaleSyncIncoming(incoming)) {
                skippedIncoming = true;
                const local = currentRealById.get(incoming.id);
                if (local && !this.deletedRecipeIds.has(incoming.id)) {
                  reconciled.push(local);
                }
              } else {
                reconciled.push(this.applyProtectedLocalFields(incoming));
                syncedServerItems.push(incoming);
              }
            }

            for (const [id, local] of currentRealById) {
              if (!seen.has(id)) {
                const updatedDuringSync =
                  isProtected(id) ||
                  this.getSyncSeq(id) !== (startSyncSeqSnapshot.get(id) ?? 0);
                if (updatedDuringSync && !this.deletedRecipeIds.has(id)) {
                  reconciled.push(local);
                } else if (!updatedDuringSync) {
                  removedServerIds.push(id);
                }
              }
            }

            return {
              list: sortByUpdatedDesc(reconciled),
              skippedIncoming,
              syncedServerItems,
              removedServerIds,
            };
          };

          let finalFull: Recipe[] = [];
          let skippedAny = false;
          let finalSyncedServerItems: Recipe[] = [];
          let finalRemovedServerIds: string[] = [];
          for (;;) {
            if (isStaleAuth()) return;
            const seqBeforeStorage = this.globalMutationSeq;
            const syncSeqBeforeStorage = this.globalSyncSeq;
            const { list, skippedIncoming, syncedServerItems, removedServerIds } = reconcileFull();
            await this.storage.replaceRecipes(list);
            if (isStaleAuth()) return;
            if (
              this.globalMutationSeq === seqBeforeStorage &&
              this.globalSyncSeq === syncSeqBeforeStorage
            ) {
              finalFull = list;
              skippedAny = skippedIncoming;
              finalSyncedServerItems = syncedServerItems;
              finalRemovedServerIds = removedServerIds;
              break;
            }
          }
          this.recipes = finalFull;

          for (const item of finalSyncedServerItems) {
            this.deletedRecipeIds.delete(item.id);
            this.recordServerUpdatedAt(item.id, item.updated_at);
            this.bumpSyncSeq(item.id);
          }
          for (const removedId of finalRemovedServerIds) {
            this.clearLocalFieldState(removedId);
            this.clearChecklistIfSelected(removedId);
            this.bumpSyncSeq(removedId);
          }

          if (!skippedAny) {
            await this.storage.setLastSyncedAt(response.server_time);
            if (isStaleAuth()) return;
            this.lastSyncedAt = response.server_time;
          }

          const incomingIds = new Set(plainIncoming.map((r) => r.id));
          for (const deletedId of Array.from(this.deletedRecipeIds)) {
            if (!incomingIds.has(deletedId) && !isProtected(deletedId)) {
              this.deletedRecipeIds.delete(deletedId);
            }
          }
        } else {
          let remaining = plainIncoming.filter(
            (item) => !isProtected(item.id) && !isStaleSyncIncoming(item),
          );
          if (remaining.length > 0) {
            await this.storage.upsertRecipes(
              remaining.map((item) => this.applyProtectedLocalFields(item)),
            );
            if (isStaleAuth()) return;
          }

          for (;;) {
            if (isStaleAuth()) return;
            const seqBefore = this.globalMutationSeq;
            const syncSeqBefore = this.globalSyncSeq;
            const newlyProtected: Recipe[] = [];
            const nextRemaining: Recipe[] = [];
            for (const item of remaining) {
              if (isProtected(item.id) || isStaleSyncIncoming(item)) {
                newlyProtected.push(item);
              } else {
                nextRemaining.push(item);
              }
            }
            remaining = nextRemaining;
            for (const item of newlyProtected) {
              await this.syncStorageWithLocal(item.id, epoch);
              if (isStaleAuth()) return;
            }
            if (
              this.globalMutationSeq === seqBefore &&
              this.globalSyncSeq === syncSeqBefore
            ) {
              break;
            }
          }

          const currentReal = stripDemoRecipes(this.recipes).map(toPlainRecipe);
          const appliedRemaining = remaining.map((item) => this.applyProtectedLocalFields(item));
          this.recipes = mergeRecipeList(currentReal, appliedRemaining);

          for (const item of remaining) {
            this.deletedRecipeIds.delete(item.id);
            this.recordServerUpdatedAt(item.id, item.updated_at);
            this.bumpSyncSeq(item.id);
          }

          if (remaining.length === plainIncoming.length) {
            await this.storage.setLastSyncedAt(response.server_time);
            if (isStaleAuth()) return;
            this.lastSyncedAt = response.server_time;
          }
        }

        if (isStaleAuth()) return;
        this.authenticated = true;
        if (getSessionToken().length > 0) {
          this.authRequired = true;
        }
        this.syncState = 'online';
        this.updatePolling();
      } catch (err) {
        if (isStaleAuth()) return;
        if (err instanceof ApiError && err.status === 401) {
          this.handleUnauthorized();
          return;
        }
        this.stopPolling();
        if (this.recipes.length === 0) {
          if (this.isLocked || this.authRequired || getSessionToken().length > 0) {
            this.syncState = this.isLocked ? 'idle' : 'offline';
          } else {
            // Keep demo recipes strictly in memory; never persist demo data to IndexedDB.
            this.recipes = sortByUpdatedDesc(DEMO_RECIPES.map(cloneRecipe));
            this.syncState = 'demo';
          }
        } else if (previousState === 'demo' || this.isOnlyDemoData()) {
          this.syncState = 'demo';
        } else {
          this.syncState = 'offline';
        }
      }
    };

    const promise = run().finally(() => {
      if (this.syncingPromise === promise) {
        this.syncingPromise = null;
      }
    });
    this.syncingPromise = promise;
    return promise;
  }

  private async syncStorageWithLocal(id: string, epoch = this.authEpoch): Promise<void> {
    for (;;) {
      if (this.authEpoch !== epoch || this.isLocked) return;
      const seqBefore = this.globalMutationSeq;
      const syncSeqBefore = this.globalSyncSeq;
      const latestLocal = this.recipes.find((r) => r.id === id);
      if (latestLocal && latestLocal.owner_id !== DEMO_OWNER_ID) {
        await this.storage.upsertRecipe(toPlainRecipe(latestLocal));
      } else if (
        this.deletedRecipeIds.has(id) ||
        (this.syncState !== 'demo' && !this.isOnlyDemoData())
      ) {
        await this.storage.deleteRecipe(id);
      }
      if (this.authEpoch !== epoch || this.isLocked) return;
      if (
        this.globalMutationSeq === seqBefore &&
        this.globalSyncSeq === syncSeqBefore
      ) {
        return;
      }
    }
  }

  private isOnlyDemoData(): boolean {
    return (
      this.recipes.length > 0 &&
      this.recipes.every((r) => r.owner_id === DEMO_OWNER_ID)
    );
  }

  private async fetchSingleRecipe(id: string): Promise<void> {
    if (this.isLocked) return;
    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;
    const seq = ++this.detailRequestSeq;
    const startMutationSeq = this.getMutationSeq(id);
    const startSyncSeq = this.getSyncSeq(id);
    const wasPendingAtStart = this.hasPendingMutation(id);
    const isCurrent = () =>
      !isStaleAuth() && this.detailRequestSeq === seq && this.selectedRecipeId === id;
    const isStaleMutation = () =>
      wasPendingAtStart ||
      this.hasPendingMutation(id) ||
      this.getMutationSeq(id) !== startMutationSeq;
    const isStaleSync = () => this.getSyncSeq(id) !== startSyncSeq;

    this.loadingDetail = !this.recipes.some((r) => r.id === id);
    try {
      const fresh = cloneRecipe(await apiFetchRecipe(id));
      if (
        isStaleAuth() ||
        isStaleMutation() ||
        isStaleSync() ||
        this.isOlderThanServer(id, fresh.updated_at)
      ) {
        return;
      }
      const plainFresh = this.applyProtectedLocalFields(fresh);
      await this.storage.upsertRecipe(plainFresh);
      if (isStaleAuth()) return;
      if (isStaleMutation() || isStaleSync() || this.isOlderThanServer(id, fresh.updated_at)) {
        await this.syncStorageWithLocal(id, epoch);
        return;
      }
      this.deletedRecipeIds.delete(plainFresh.id);
      this.recordServerUpdatedAt(fresh.id, fresh.updated_at);
      this.bumpSyncSeq(plainFresh.id);
      const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
      this.recipes = mergeRecipeList(nonDemo, [plainFresh]);
      this.updatePolling();
    } catch (err) {
      if (isStaleAuth()) return;
      if (err instanceof ApiError && err.status === 401) {
        this.handleUnauthorized();
        return;
      }
      if (err instanceof ApiError && err.status === 404) {
        if (isStaleMutation() || isStaleSync()) {
          return;
        }
        await this.purgeDeletedRecipe(id);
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
    if (this.isLocked) return;
    const target = this.recipes.find((r) => r.id === id);
    if (!target) return;

    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;
    const seq = this.beginMutation(id);
    const favSeq = this.bumpFavoriteMutationSeq(id);
    let markedInflight = false;
    try {
      const plainTarget = toPlainRecipe(target);
      const nextFavorite = !plainTarget.is_favorite;
      const optimistic: Recipe = {
        ...plainTarget,
        is_favorite: nextFavorite,
        updated_at: new Date().toISOString(),
      };
      this.recipes = mergeRecipeList(this.recipes, [optimistic]);

      const isDemo = this.syncState === 'demo' || optimistic.owner_id === DEMO_OWNER_ID;
      const shouldSyncOnline =
        !isDemo && (this.syncState === 'online' || this.syncState === 'syncing');

      if (!isDemo && shouldSyncOnline && this.getFavoriteMutationSeq(id) === favSeq) {
        this.setInflightLocalFields(id, { is_favorite: nextFavorite });
        markedInflight = true;
      } else if (!isDemo && !shouldSyncOnline && this.getFavoriteMutationSeq(id) === favSeq) {
        this.clearInflightLocalField(id, 'is_favorite');
        if (!this.deletedRecipeIds.has(id)) {
          this.recordUnsyncedLocalFields(id, { is_favorite: nextFavorite });
        }
      }
      if (!isDemo) {
        await this.storage.upsertRecipe(optimistic);
        if (isStaleAuth()) return;
      }

      if (shouldSyncOnline) {
        try {
          const savedRaw = cloneRecipe(await apiUpdateRecipe(id, { is_favorite: nextFavorite }));
          if (isStaleAuth()) return;
          if (this.getFavoriteMutationSeq(id) === favSeq) {
            this.clearInflightLocalField(id, 'is_favorite');
            this.clearUnsyncedLocalField(id, 'is_favorite');
            markedInflight = false;
          }
          if (!this.deletedRecipeIds.has(id)) {
            this.recordServerUpdatedAt(savedRaw.id, savedRaw.updated_at);
            const saved = this.applyProtectedLocalFields(savedRaw);
            if (this.recipeMutationSeq.get(id) === seq) {
              this.globalMutationSeq += 1;
              this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
              await this.storage.upsertRecipe(saved);
            }
          }
        } catch (err) {
          if (isStaleAuth()) return;
          if (this.getFavoriteMutationSeq(id) === favSeq) {
            this.clearInflightLocalField(id, 'is_favorite');
            markedInflight = false;
          }
          if (err instanceof ApiError && err.status === 401) {
            this.handleUnauthorized();
            return;
          }
          if (err instanceof ApiError && err.status === 404) {
            await this.purgeDeletedRecipe(id, {
              navigateToList: true,
              toastMessage: 'このレシピはすでに削除されています',
            });
          } else if (this.getFavoriteMutationSeq(id) === favSeq && !this.deletedRecipeIds.has(id)) {
            this.recordUnsyncedLocalFields(id, { is_favorite: nextFavorite });
            this.showToast('通信できなかったため端末内にのみ保存しました');
          }
        }
      }
    } finally {
      if (!isStaleAuth()) {
        if (markedInflight && this.getFavoriteMutationSeq(id) === favSeq) {
          this.clearInflightLocalField(id, 'is_favorite');
        }
        this.endMutation(id);
      }
    }
  }

  async saveMemo(id: string, memo: string): Promise<boolean> {
    if (this.isLocked) return false;
    const target = this.recipes.find((r) => r.id === id);
    if (!target) return false;

    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;
    const seq = this.beginMutation(id);
    const memoSeq = this.bumpMemoMutationSeq(id);
    let markedInflight = false;
    try {
      const plainTarget = toPlainRecipe(target);
      const optimistic: Recipe = {
        ...plainTarget,
        memo,
        updated_at: new Date().toISOString(),
      };
      this.recipes = mergeRecipeList(this.recipes, [optimistic]);

      const isDemo = this.syncState === 'demo' || optimistic.owner_id === DEMO_OWNER_ID;
      const shouldSyncOnline =
        !isDemo && (this.syncState === 'online' || this.syncState === 'syncing');

      if (!isDemo && shouldSyncOnline && this.getMemoMutationSeq(id) === memoSeq) {
        this.setInflightLocalFields(id, { memo });
        markedInflight = true;
      } else if (!isDemo && !shouldSyncOnline && this.getMemoMutationSeq(id) === memoSeq) {
        this.clearInflightLocalField(id, 'memo');
        if (!this.deletedRecipeIds.has(id)) {
          this.recordUnsyncedLocalFields(id, { memo });
        }
      }
      if (!isDemo) {
        await this.storage.upsertRecipe(optimistic);
        if (isStaleAuth()) return false;
      }

      if (shouldSyncOnline) {
        try {
          const savedRaw = cloneRecipe(await apiUpdateRecipe(id, { memo }));
          if (isStaleAuth()) return false;
          if (this.getMemoMutationSeq(id) === memoSeq) {
            this.clearInflightLocalField(id, 'memo');
            this.clearUnsyncedLocalField(id, 'memo');
            markedInflight = false;
          }
          if (!this.deletedRecipeIds.has(id)) {
            this.recordServerUpdatedAt(savedRaw.id, savedRaw.updated_at);
            const saved = this.applyProtectedLocalFields(savedRaw);
            if (this.recipeMutationSeq.get(id) === seq) {
              this.globalMutationSeq += 1;
              this.recipes = mergeRecipeList(stripDemoRecipes(this.recipes), [saved]);
              await this.storage.upsertRecipe(saved);
            }
          }
        } catch (err) {
          if (isStaleAuth()) return false;
          if (this.getMemoMutationSeq(id) === memoSeq) {
            this.clearInflightLocalField(id, 'memo');
            markedInflight = false;
          }
          if (err instanceof ApiError && err.status === 401) {
            this.handleUnauthorized();
            return false;
          }
          if (err instanceof ApiError && err.status === 404) {
            await this.purgeDeletedRecipe(id, {
              navigateToList: true,
              toastMessage: 'このレシピはすでに削除されています',
            });
          } else if (this.getMemoMutationSeq(id) === memoSeq && !this.deletedRecipeIds.has(id)) {
            this.recordUnsyncedLocalFields(id, { memo });
            this.showToast('メモを端末内に保存しました（オフライン）');
          }
        }
      }
      return true;
    } finally {
      if (!isStaleAuth()) {
        if (markedInflight && this.getMemoMutationSeq(id) === memoSeq) {
          this.clearInflightLocalField(id, 'memo');
        }
        this.endMutation(id);
      }
    }
  }

  async updateRecipe(id: string, patch: UpdateRecipeRequest): Promise<Recipe> {
    if (this.isLocked) {
      throw new ApiError('認証が必要です', 401);
    }
    const target = this.recipes.find((r) => r.id === id);
    if (!target) {
      throw new Error('対象のレシピが見つかりません');
    }
    if (isRecipePending(target.status)) {
      throw new Error('AI解析中のため保存できません。解析完了後に再度お試しください。');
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

    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;
    const previous = toPlainRecipe(target);
    const isDemo = this.syncState === 'demo' || previous.owner_id === DEMO_OWNER_ID;

    const seq = this.beginMutation(id);
    let memoSeq: number | null = null;
    let favSeq: number | null = null;
    let markedMemoInflight = false;
    let markedFavInflight = false;
    try {
      const normalizedTags =
        patch.tags !== undefined
          ? Array.from(new Set(patch.tags.map((t) => t.trim()).filter(Boolean)))
          : previous.tags;
      const normalizedIngredients =
        patch.ingredients !== undefined
          ? normalizeIngredients(patch.ingredients)
          : previous.ingredients;
      const normalizedSteps =
        patch.steps !== undefined ? normalizeSteps(patch.steps) : previous.steps;

      const ingredientsChanged =
        patch.ingredients !== undefined &&
        !areIngredientsEqual(previous.ingredients, normalizedIngredients);
      const stepsChanged =
        patch.steps !== undefined && !areStepsEqual(previous.steps, normalizedSteps);

      const unsynced = !isDemo ? this.unsyncedLocalFields.get(id) : undefined;
      const inflight = !isDemo ? this.inflightLocalFields.get(id) : undefined;
      const priorInflightMemo = inflight?.memo;
      const priorInflightFavorite = inflight?.is_favorite;
      const mergedMemo = patch.memo !== undefined ? patch.memo : (priorInflightMemo ?? unsynced?.memo);
      const mergedFavorite =
        patch.is_favorite !== undefined
          ? patch.is_favorite
          : (priorInflightFavorite ?? unsynced?.is_favorite);
      memoSeq = !isDemo && mergedMemo !== undefined ? this.bumpMemoMutationSeq(id) : null;
      favSeq = !isDemo && mergedFavorite !== undefined ? this.bumpFavoriteMutationSeq(id) : null;

      if (!isDemo && memoSeq !== null && this.getMemoMutationSeq(id) === memoSeq) {
        this.setInflightLocalFields(id, { memo: mergedMemo });
        markedMemoInflight = true;
      }
      if (!isDemo && favSeq !== null && this.getFavoriteMutationSeq(id) === favSeq) {
        this.setInflightLocalFields(id, { is_favorite: mergedFavorite });
        markedFavInflight = true;
      }

      const cleanPatch: UpdateRecipeRequest = {
        ...patch,
        ...(patch.title !== undefined ? { title: patch.title.trim() } : {}),
        ...(patch.summary !== undefined ? { summary: patch.summary.trim() } : {}),
        ...(patch.tags !== undefined ? { tags: normalizedTags } : {}),
        ...(patch.ingredients !== undefined ? { ingredients: normalizedIngredients } : {}),
        ...(patch.steps !== undefined ? { steps: normalizedSteps } : {}),
        ...(validatedCoverImage !== undefined ? { cover_image: validatedCoverImage } : {}),
        ...(mergedMemo !== undefined ? { memo: mergedMemo } : {}),
        ...(mergedFavorite !== undefined ? { is_favorite: mergedFavorite } : {}),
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
        if (isStaleAuth()) return;
        if (ingredientsChanged) {
          await this.resetIngredientChecks(id);
        }
        if (isStaleAuth()) return;
        if (stepsChanged) {
          await this.resetStepCompletes(id);
        }
      };

      if (isDemo) {
        await resetEditedChecklists();
        this.showToast('レシピを保存しました');
        return optimistic;
      }

      await this.storage.upsertRecipe(optimistic);
      if (isStaleAuth()) {
        throw new ApiError('認証が解除されました', 401);
      }

      try {
        const savedRaw = cloneRecipe(await apiUpdateRecipe(id, cleanPatch));
        if (isStaleAuth()) {
          return savedRaw;
        }
        if (memoSeq !== null && this.getMemoMutationSeq(id) === memoSeq) {
          this.clearInflightLocalField(id, 'memo');
          this.clearUnsyncedLocalField(id, 'memo');
          markedMemoInflight = false;
        }
        if (favSeq !== null && this.getFavoriteMutationSeq(id) === favSeq) {
          this.clearInflightLocalField(id, 'is_favorite');
          this.clearUnsyncedLocalField(id, 'is_favorite');
          markedFavInflight = false;
        }
        if (!this.deletedRecipeIds.has(id)) {
          this.recordServerUpdatedAt(savedRaw.id, savedRaw.updated_at);
        }
        const saved = this.applyProtectedLocalFields(savedRaw);
        if (this.recipeMutationSeq.get(id) === seq && !this.deletedRecipeIds.has(id)) {
          await resetEditedChecklists();
          if (isStaleAuth()) return saved;
        }
        if (this.recipeMutationSeq.get(id) === seq && !this.deletedRecipeIds.has(id)) {
          this.globalMutationSeq += 1;
          const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
          this.recipes = mergeRecipeList(nonDemo, [saved]);
          await this.storage.upsertRecipe(saved);
          if (isStaleAuth()) return saved;
          this.syncState = 'online';
          this.updatePolling();
          this.showToast('レシピを保存しました');
        }
        return saved;
      } catch (err) {
        if (isStaleAuth()) {
          throw err;
        }
        if (err instanceof ApiError && err.status === 401) {
          this.handleUnauthorized();
          throw err;
        }
        if (err instanceof ApiError && err.status === 404) {
          await this.purgeDeletedRecipe(id, {
            navigateToList: true,
            toastMessage: 'このレシピはすでに削除されています',
          });
        } else {
          if (memoSeq !== null && this.getMemoMutationSeq(id) === memoSeq) {
            this.clearInflightLocalField(id, 'memo');
            markedMemoInflight = false;
            if (priorInflightMemo !== undefined && !this.deletedRecipeIds.has(id)) {
              this.recordUnsyncedLocalFields(id, { memo: priorInflightMemo });
            }
          }
          if (favSeq !== null && this.getFavoriteMutationSeq(id) === favSeq) {
            this.clearInflightLocalField(id, 'is_favorite');
            markedFavInflight = false;
            if (priorInflightFavorite !== undefined && !this.deletedRecipeIds.has(id)) {
              this.recordUnsyncedLocalFields(id, { is_favorite: priorInflightFavorite });
            }
          }
          if (this.recipeMutationSeq.get(id) === seq) {
            this.globalMutationSeq += 1;
            const currentWithoutId = this.recipes.filter((r) => r.id !== id).map(toPlainRecipe);
            this.recipes = mergeRecipeList(currentWithoutId, [previous]);
            await this.storage.upsertRecipe(previous);
            if (!isStaleAuth()) {
              this.showToast('レシピの保存に失敗しました');
            }
          }
        }
        throw err;
      }
    } finally {
      if (!isStaleAuth()) {
        if (markedMemoInflight && memoSeq !== null && this.getMemoMutationSeq(id) === memoSeq) {
          this.clearInflightLocalField(id, 'memo');
        }
        if (markedFavInflight && favSeq !== null && this.getFavoriteMutationSeq(id) === favSeq) {
          this.clearInflightLocalField(id, 'is_favorite');
        }
        this.endMutation(id);
      }
    }
  }

  async removeRecipe(id: string): Promise<void> {
    if (this.isLocked) return;
    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;
    const target = this.recipes.find((r) => r.id === id);
    const isDemo = this.syncState === 'demo' || target?.owner_id === DEMO_OWNER_ID;

    this.beginMutation(id);
    try {
      if (!isDemo && (this.syncState === 'online' || this.syncState === 'syncing')) {
        try {
          await apiDeleteRecipe(id);
          if (isStaleAuth()) return;
        } catch (err) {
          if (isStaleAuth()) return;
          if (err instanceof ApiError && err.status === 401) {
            this.handleUnauthorized();
            return;
          }
          if (!(err instanceof ApiError && err.status === 404)) {
            this.showToast('サーバーから削除できませんでした');
            return;
          }
          // Treat 404 as already deleted on the server and clean up locally.
        }
      }

      if (isStaleAuth()) return;
      await this.purgeDeletedRecipe(id, {
        navigateToList: true,
        toastMessage: 'レシピを削除しました',
      });
    } finally {
      if (!isStaleAuth()) {
        this.endMutation(id);
      }
    }
  }

  async submitIngest(payload: IngestRecipeRequest): Promise<Recipe> {
    if (this.isLocked) {
      throw new ApiError('認証が必要です', 401);
    }
    if (this.syncState === 'demo') {
      const localRecipe = createDemoRecipeFromIngest(payload);
      this.deletedRecipeIds.delete(localRecipe.id);
      this.clearLocalFieldState(localRecipe.id);
      this.bumpMutationSeq(localRecipe.id);
      this.recipes = mergeRecipeList(this.recipes, [localRecipe]);
      this.showToast('デモモードでレシピを追加しました');
      return localRecipe;
    }

    if (this.syncState === 'offline') {
      throw new Error(
        'オフライン中はレシピをサーバーへ送信できません。接続が戻ってから再度お試しください。',
      );
    }

    const epoch = this.authEpoch;
    const isStaleAuth = () => this.authEpoch !== epoch || this.isLocked;
    const startMutationSeq = new Map(this.recipeMutationSeq);
    const startSyncSeq = new Map(this.recipeSyncSeq);
    const pendingAtStart = new Set(this.pendingMutations.keys());

    let rawRecipe: Recipe;
    let duplicate: boolean;
    try {
      const result = await apiIngestRecipe(payload);
      rawRecipe = cloneRecipe(result.recipe);
      duplicate = result.duplicate;
    } catch (err) {
      if (!isStaleAuth() && err instanceof ApiError && err.status === 401) {
        this.handleUnauthorized();
      }
      throw err;
    }
    if (isStaleAuth()) {
      throw new ApiError('認証が解除されました', 401);
    }

    if (duplicate) {
      const id = rawRecipe.id;
      const isProtected = () =>
        pendingAtStart.has(id) ||
        this.hasPendingMutation(id) ||
        this.getMutationSeq(id) !== (startMutationSeq.get(id) ?? 0);
      const isStaleSync = () =>
        this.getSyncSeq(id) !== (startSyncSeq.get(id) ?? 0) ||
        this.isOlderThanServer(id, rawRecipe.updated_at);

      if (this.deletedRecipeIds.has(id)) {
        throw new Error('このレシピはすでに削除されています');
      }

      this.syncState = 'online';

      if (isProtected() || isStaleSync()) {
        const localCurrent = this.recipes.find((r) => r.id === id);
        const resultRecipe = localCurrent ? toPlainRecipe(localCurrent) : this.applyProtectedLocalFields(rawRecipe);
        this.updatePolling();
        this.showToast('このレシピはすでに登録済みです');
        if (this.selectedRecipeId !== resultRecipe.id) {
          this.navigateToRecipe(resultRecipe.id, { skipFetch: true });
        }
        return resultRecipe;
      }

      const recipeToStore = this.applyProtectedLocalFields(rawRecipe);
      await this.storage.upsertRecipe(recipeToStore);
      if (isStaleAuth()) {
        throw new ApiError('認証が解除されました', 401);
      }
      if (this.deletedRecipeIds.has(id) || isProtected() || isStaleSync()) {
        await this.syncStorageWithLocal(id, epoch);
        if (isStaleAuth()) {
          throw new ApiError('認証が解除されました', 401);
        }
        if (this.deletedRecipeIds.has(id)) {
          throw new Error('このレシピはすでに削除されています');
        }
        const localCurrent = this.recipes.find((r) => r.id === id);
        const resultRecipe = localCurrent ? toPlainRecipe(localCurrent) : recipeToStore;
        this.updatePolling();
        this.showToast('このレシピはすでに登録済みです');
        if (this.selectedRecipeId !== resultRecipe.id) {
          this.navigateToRecipe(resultRecipe.id, { skipFetch: true });
        }
        return resultRecipe;
      }

      this.recordServerUpdatedAt(rawRecipe.id, rawRecipe.updated_at);
      this.bumpSyncSeq(rawRecipe.id);
      const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
      this.recipes = mergeRecipeList(nonDemo, [recipeToStore]);
      this.updatePolling();
      this.showToast('このレシピはすでに登録済みです');
      if (this.selectedRecipeId !== recipeToStore.id) {
        this.navigateToRecipe(recipeToStore.id, { skipFetch: true });
      }
      return recipeToStore;
    }

    this.deletedRecipeIds.delete(rawRecipe.id);
    this.clearLocalFieldState(rawRecipe.id);
    this.recordServerUpdatedAt(rawRecipe.id, rawRecipe.updated_at);
    this.bumpMutationSeq(rawRecipe.id);
    const nonDemo = stripDemoRecipes(this.recipes).map(toPlainRecipe);
    this.recipes = mergeRecipeList(nonDemo, [rawRecipe]);
    await this.storage.upsertRecipe(rawRecipe);
    if (isStaleAuth()) {
      throw new ApiError('認証が解除されました', 401);
    }
    this.syncState = 'online';
    this.updatePolling();
    this.showToast('レシピの取り込みを開始しました');
    return rawRecipe;
  }

  async loadChecklist(recipeId: string): Promise<void> {
    if (this.isLocked) return;
    const epoch = this.authEpoch;
    const seq = ++this.checklistRequestSeq;
    const loaded = await this.storage.getChecklist(recipeId);
    if (
      this.authEpoch === epoch &&
      !this.isLocked &&
      this.checklistRequestSeq === seq &&
      this.selectedRecipeId === recipeId
    ) {
      this.checklist = loaded;
    }
  }

  private async updateChecklist(
    recipeId: string,
    mutate: (current: RecipeChecklistState) => RecipeChecklistState,
  ): Promise<void> {
    if (this.isLocked) return;
    const epoch = this.authEpoch;
    const seq = ++this.checklistRequestSeq;
    const current =
      this.checklist.recipeId === recipeId
        ? toPlainChecklist(this.checklist)
        : await this.storage.getChecklist(recipeId);
    if (this.authEpoch !== epoch || this.isLocked) return;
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
