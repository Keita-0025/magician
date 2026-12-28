<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import IngestModal from './components/IngestModal.svelte';
  import PasscodeLock from './components/PasscodeLock.svelte';
  import RecipeDetail from './components/RecipeDetail.svelte';
  import RecipeEditor from './components/RecipeEditor.svelte';
  import RecipeList from './components/RecipeList.svelte';
  import { canEditRecipe, shouldCloseEditSession } from './lib/recipeEdit';
  import { recipeStore } from './lib/store.svelte';

  let ingestOpen = $state(false);
  let editingRecipeId = $state<string | null>(null);
  let unsavedMemo = $state<{ recipeId: string; memo: string } | null>(null);
  let editSessionSeq = 0;

  $effect(() => {
    if (recipeStore.isLocked) {
      if (ingestOpen) ingestOpen = false;
      if (editingRecipeId !== null) {
        editSessionSeq += 1;
        editingRecipeId = null;
      }
      if (unsavedMemo !== null) {
        unsavedMemo = null;
      }
    }
  });

  $effect(() => {
    const selectedId = recipeStore.selectedRecipeId;
    const selectedRecipe = recipeStore.selectedRecipe;
    if (!selectedId || !selectedRecipe || (editingRecipeId && editingRecipeId !== selectedId)) {
      if (editingRecipeId !== null) {
        editSessionSeq += 1;
        editingRecipeId = null;
      }
    }
    if (unsavedMemo && (!selectedId || !selectedRecipe || unsavedMemo.recipeId !== selectedId)) {
      unsavedMemo = null;
    }
  });

  const isEditing = $derived(
    Boolean(
      editingRecipeId &&
        recipeStore.selectedRecipe &&
        editingRecipeId === recipeStore.selectedRecipe.id,
    ),
  );

  function scrollTopInstant(): void {
    if (typeof window !== 'undefined') {
      window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
    }
  }

  function enterEditMode(id: string, draftMemo?: string): void {
    const target = recipeStore.recipes.find((r) => r.id === id);
    if (!canEditRecipe(target)) {
      recipeStore.showToast('AI解析が完了するまで編集できません');
      return;
    }
    if (draftMemo !== undefined) {
      unsavedMemo = { recipeId: id, memo: draftMemo };
    } else if (unsavedMemo?.recipeId === id) {
      unsavedMemo = null;
    }
    editSessionSeq += 1;
    editingRecipeId = id;
    scrollTopInstant();
  }

  function exitEditMode(options: { clearUnsavedMemo?: boolean } = {}): void {
    if (options.clearUnsavedMemo && editingRecipeId && unsavedMemo?.recipeId === editingRecipeId) {
      unsavedMemo = null;
    }
    editSessionSeq += 1;
    editingRecipeId = null;
    scrollTopInstant();
  }

  onMount(() => {
    void recipeStore.init();
  });

  onDestroy(() => {
    recipeStore.destroy();
  });
</script>

<div class="app-shell">
  {#if recipeStore.checkingAuth}
    <div class="detail-fallback" role="status" aria-live="polite">
      <p>認証状態を確認しています...</p>
    </div>
  {:else if recipeStore.isLocked}
    <PasscodeLock onSubmit={(passcode) => recipeStore.login(passcode)} />
  {:else if recipeStore.selectedRecipeId}
    {#if recipeStore.selectedRecipe}
      {#if isEditing}
        <RecipeEditor
          recipe={recipeStore.selectedRecipe}
          initialMemo={
            unsavedMemo?.recipeId === recipeStore.selectedRecipe.id ? unsavedMemo.memo : null
          }
          onCancel={() => exitEditMode()}
          onCloseClean={() => exitEditMode({ clearUnsavedMemo: true })}
          onSave={async (id, patch) => {
            const startedSessionSeq = editSessionSeq;
            await recipeStore.updateRecipe(id, patch);
            if (shouldCloseEditSession(editSessionSeq, startedSessionSeq, editingRecipeId, id)) {
              exitEditMode({ clearUnsavedMemo: true });
            }
          }}
        />
      {:else}
        <RecipeDetail
          recipe={recipeStore.selectedRecipe}
          checklist={recipeStore.checklist}
          unsavedMemo={
            unsavedMemo?.recipeId === recipeStore.selectedRecipe.id ? unsavedMemo.memo : null
          }
          onBack={() => recipeStore.navigateToList()}
          onEdit={(draftMemo) => {
            if (recipeStore.selectedRecipe) {
              enterEditMode(recipeStore.selectedRecipe.id, draftMemo);
            }
          }}
          onToggleFavorite={(id) => void recipeStore.toggleFavorite(id)}
          onSaveMemo={async (id, memo) => {
            const ok = await recipeStore.saveMemo(id, memo);
            if (ok && unsavedMemo?.recipeId === id) {
              unsavedMemo = null;
            }
            return ok;
          }}
          onDelete={(id) => recipeStore.removeRecipe(id)}
          onToggleIngredient={(id, idx) => void recipeStore.toggleIngredientCheck(id, idx)}
          onResetIngredients={(id) => void recipeStore.resetIngredientChecks(id)}
          onToggleStep={(id, order) => void recipeStore.toggleStepComplete(id, order)}
          onResetSteps={(id) => void recipeStore.resetStepCompletes(id)}
          onNotify={(msg) => recipeStore.showToast(msg)}
        />
      {/if}
    {:else if !recipeStore.booted || recipeStore.loadingDetail || recipeStore.syncState === 'idle' || recipeStore.syncState === 'syncing'}
      <div class="detail-fallback">
        <p>レシピを読み込んでいます...</p>
      </div>
    {:else}
      <div class="detail-fallback">
        <h2>レシピが見つかりません</h2>
        <p>削除されたか、リンクが正しくない可能性があります。</p>
        <button
          type="button"
          class="accent-btn"
          onclick={() => recipeStore.navigateToList()}
        >
          レシピ一覧へ戻る
        </button>
      </div>
    {/if}
  {:else}
    <RecipeList
      recipes={recipeStore.filteredRecipes}
      totalCount={recipeStore.recipes.length}
      tags={recipeStore.tags}
      query={recipeStore.query}
      activeTag={recipeStore.activeTag}
      favoritesOnly={recipeStore.favoritesOnly}
      syncState={recipeStore.syncState}
      showLockButton={recipeStore.authRequired}
      onLock={() => void recipeStore.lock()}
      onQueryChange={(v) => (recipeStore.query = v)}
      onTagSelect={(tag) => (recipeStore.activeTag = tag)}
      onFavoritesToggle={(only) => (recipeStore.favoritesOnly = only)}
      onSelectRecipe={(id) => recipeStore.navigateToRecipe(id)}
      onOpenIngest={() => (ingestOpen = true)}
      onRefresh={() => void recipeStore.syncWithServer({ silent: false })}
    />
  {/if}

  {#if !recipeStore.isLocked && !recipeStore.checkingAuth}
    <IngestModal
      open={ingestOpen}
      isDemoMode={recipeStore.isDemoMode}
      onClose={() => (ingestOpen = false)}
      onSubmit={(payload) => recipeStore.submitIngest(payload)}
      onCreated={(recipe) => {
        ingestOpen = false;
        if (!recipeStore.isLocked && recipeStore.selectedRecipeId !== recipe.id) {
          recipeStore.navigateToRecipe(recipe.id);
        }
      }}
    />
  {/if}

  {#if recipeStore.toastMessage}
    <div class="toast" role="status" aria-live="polite">
      {recipeStore.toastMessage}
    </div>
  {/if}
</div>
