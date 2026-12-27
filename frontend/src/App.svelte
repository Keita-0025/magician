<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import IngestModal from './components/IngestModal.svelte';
  import RecipeDetail from './components/RecipeDetail.svelte';
  import RecipeList from './components/RecipeList.svelte';
  import { recipeStore } from './lib/store.svelte';

  let ingestOpen = $state(false);

  onMount(() => {
    void recipeStore.init();
  });

  onDestroy(() => {
    recipeStore.destroy();
  });
</script>

<div class="app-shell">
  {#if recipeStore.selectedRecipeId}
    {#if recipeStore.selectedRecipe}
      <RecipeDetail
        recipe={recipeStore.selectedRecipe}
        checklist={recipeStore.checklist}
        onBack={() => recipeStore.navigateToList()}
        onToggleFavorite={(id) => void recipeStore.toggleFavorite(id)}
        onSaveMemo={(id, memo) => recipeStore.saveMemo(id, memo)}
        onDelete={(id) => recipeStore.removeRecipe(id)}
        onToggleIngredient={(id, idx) => void recipeStore.toggleIngredientCheck(id, idx)}
        onResetIngredients={(id) => void recipeStore.resetIngredientChecks(id)}
        onToggleStep={(id, order) => void recipeStore.toggleStepComplete(id, order)}
        onResetSteps={(id) => void recipeStore.resetStepCompletes(id)}
        onNotify={(msg) => recipeStore.showToast(msg)}
      />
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
          class="btn-primary"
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
      onQueryChange={(v) => (recipeStore.query = v)}
      onTagSelect={(tag) => (recipeStore.activeTag = tag)}
      onFavoritesToggle={(only) => (recipeStore.favoritesOnly = only)}
      onSelectRecipe={(id) => recipeStore.navigateToRecipe(id)}
      onToggleFavorite={(id) => void recipeStore.toggleFavorite(id)}
      onOpenIngest={() => (ingestOpen = true)}
      onRefresh={() => void recipeStore.syncWithServer({ silent: false })}
    />
  {/if}

  <IngestModal
    open={ingestOpen}
    isDemoMode={recipeStore.isDemoMode}
    onClose={() => (ingestOpen = false)}
    onSubmit={(payload) => recipeStore.submitIngest(payload)}
    onCreated={(recipe) => {
      ingestOpen = false;
      recipeStore.navigateToRecipe(recipe.id);
    }}
  />

  {#if recipeStore.toastMessage}
    <div class="toast" role="status" aria-live="polite">
      {recipeStore.toastMessage}
    </div>
  {/if}
</div>
