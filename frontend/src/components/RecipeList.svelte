<script lang="ts">
  import { getSafeCoverImage } from '../lib/imageCompress';
  import type { Recipe, TagCount } from '../lib/types';
  import type { SyncState } from '../lib/store.svelte';

  interface Props {
    recipes: Recipe[];
    totalCount: number;
    tags: TagCount[];
    query: string;
    activeTag: string | null;
    favoritesOnly: boolean;
    syncState: SyncState;
    showLockButton?: boolean;
    onLock?: () => void;
    onQueryChange: (value: string) => void;
    onTagSelect: (tag: string | null) => void;
    onFavoritesToggle: (only: boolean) => void;
    onSelectRecipe: (id: string) => void;
    onOpenIngest: () => void;
    onRefresh: () => void;
  }

  let {
    recipes,
    totalCount,
    tags,
    query,
    activeTag,
    favoritesOnly,
    syncState,
    showLockButton = false,
    onLock,
    onQueryChange,
    onTagSelect,
    onFavoritesToggle,
    onSelectRecipe,
    onOpenIngest,
    onRefresh,
  }: Props = $props();

  const hasActiveFilters = $derived(
    query.trim().length > 0 || activeTag !== null || favoritesOnly,
  );

  function clearAllFilters(): void {
    onQueryChange('');
    onTagSelect(null);
    onFavoritesToggle(false);
  }

  function ingredientPreview(recipe: Recipe): string {
    if (recipe.ingredients.length > 0) {
      return recipe.ingredients
        .slice(0, 4)
        .map((item) => item.name)
        .join('・');
    }
    return recipe.summary;
  }

  let failedCoverById = $state<Record<string, string>>({});

  function markCoverFailed(recipeId: string, src: string): void {
    if (failedCoverById[recipeId] === src) return;
    failedCoverById = { ...failedCoverById, [recipeId]: src };
  }

  $effect(() => {
    const activeCovers = new Map<string, string | null>();
    for (const recipe of recipes) {
      activeCovers.set(recipe.id, getSafeCoverImage(recipe.cover_image));
    }
    const entries = Object.entries(failedCoverById);
    if (entries.length === 0) return;

    let changed = false;
    const next: Record<string, string> = {};
    for (const [id, failedSrc] of entries) {
      if (activeCovers.has(id) && activeCovers.get(id) === failedSrc) {
        next[id] = failedSrc;
      } else {
        changed = true;
      }
    }
    if (changed) {
      failedCoverById = next;
    }
  });

  const recipeRows = $derived(
    recipes.map((recipe) => {
      const safeCover = getSafeCoverImage(recipe.cover_image);
      const displayCover =
        safeCover && failedCoverById[recipe.id] !== safeCover ? safeCover : null;
      return {
        recipe,
        displayCover,
        showThumb:
          Boolean(displayCover) || recipe.status === 'processing' || recipe.status === 'enriching',
        preview: ingredientPreview(recipe),
      };
    }),
  );
</script>

<div class="list-view">
  <header class="list-header">
    <div class="list-title-group">
      <h1 class="list-title">レシピ</h1>
      {#if syncState === 'demo'}
        <button
          type="button"
          class="sync-note-btn"
          onclick={onRefresh}
          title="サーバーとの再接続を試す"
        >
          デモ表示
        </button>
      {:else if syncState === 'offline'}
        <button
          type="button"
          class="sync-note-btn"
          onclick={onRefresh}
          title="タップして再同期"
        >
          オフライン
        </button>
      {:else if syncState === 'syncing'}
        <span class="sync-note-text">同期中</span>
      {/if}
    </div>

    <div class="list-header-actions">
      {#if showLockButton && onLock}
        <button
          type="button"
          class="header-lock-btn"
          onclick={onLock}
          aria-label="アプリをロック"
          title="アプリをロック"
        >
          <svg
            viewBox="0 0 24 24"
            width="16"
            height="16"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <rect x="4" y="11" width="16" height="10" rx="2.5" />
            <path d="M8 11V7.5a4 4 0 0 1 8 0V11" />
          </svg>
        </button>
      {/if}

      <button type="button" class="add-pill-btn" onclick={onOpenIngest}>
        <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" aria-hidden="true">
          <path d="M8 3v10M3 8h10" />
        </svg>
        <span>追加</span>
      </button>
    </div>
  </header>

  <div class="search-block">
    <div class="search-bar">
      <svg class="search-icon" viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <circle cx="9" cy="9" r="6" />
        <path d="M13.5 13.5L17 17" />
      </svg>
      <input
        type="search"
        class="search-input"
        placeholder="料理名・材料で検索"
        aria-label="レシピを検索"
        value={query}
        oninput={(e) => onQueryChange(e.currentTarget.value)}
      />
      {#if query.length > 0}
        <button
          type="button"
          class="search-clear"
          aria-label="検索語をクリア"
          onclick={() => onQueryChange('')}
        >
          <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" aria-hidden="true">
            <path d="M4 4l8 8M12 4l-8 8" />
          </svg>
        </button>
      {/if}
    </div>
  </div>

  <div class="filter-bar" role="region" aria-label="表示切替">
    <div class="filter-tabs" role="group" aria-label="レシピ絞り込み">
      <button
        type="button"
        class={!favoritesOnly ? 'filter-tab active' : 'filter-tab'}
        aria-pressed={!favoritesOnly}
        onclick={() => onFavoritesToggle(false)}
      >
        すべて
      </button>
      <button
        type="button"
        class={favoritesOnly ? 'filter-tab active' : 'filter-tab'}
        aria-pressed={favoritesOnly}
        onclick={() => onFavoritesToggle(true)}
      >
        お気に入り
      </button>
    </div>

    <span class="filter-count" aria-live="polite">
      {hasActiveFilters ? `${recipes.length}件` : `${totalCount}件`}
    </span>
  </div>

  {#if tags.length > 0}
    <div class="tag-links-row" role="group" aria-label="タグフィルタ">
      {#each tags as item (item.tag)}
        <button
          type="button"
          class={activeTag === item.tag ? 'tag-text-link active' : 'tag-text-link'}
          aria-pressed={activeTag === item.tag}
          onclick={() => onTagSelect(activeTag === item.tag ? null : item.tag)}
        >
          #{item.tag}
        </button>
      {/each}
    </div>
  {/if}

  <main class="recipe-rows">
    {#if recipeRows.length === 0}
      <div class="empty-state">
        {#if hasActiveFilters}
          <h2>条件に合うレシピが見つかりません</h2>
          <p>検索キーワードや絞り込み条件を変えてお試しください。</p>
          <button type="button" class="inline-outline-btn" onclick={clearAllFilters}>
            絞り込みをリセット
          </button>
        {:else if syncState === 'syncing'}
          <p>レシピを読み込んでいます...</p>
        {:else}
          <h2>まだレシピがありません</h2>
          <p>Instagram の投稿や料理メモ、写真から最初のレシピを追加しましょう。</p>
          <button type="button" class="add-pill-btn" onclick={onOpenIngest}>
            <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" aria-hidden="true">
              <path d="M8 3v10M3 8h10" />
            </svg>
            <span>レシピを追加</span>
          </button>
        {/if}
      </div>
    {:else}
      {#each recipeRows as { recipe, displayCover, showThumb, preview } (recipe.id)}
        <button
          type="button"
          class="recipe-row"
          onclick={() => onSelectRecipe(recipe.id)}
        >
          {#if showThumb}
            {#if displayCover}
              <img
                src={displayCover}
                alt=""
                class="row-thumb"
                loading="lazy"
                decoding="async"
                onerror={() => markCoverFailed(recipe.id, displayCover)}
              />
            {:else}
              <div class="row-thumb row-thumb-placeholder" aria-hidden="true">
                <span>{recipe.status === 'enriching' ? '補完中' : '解析中'}</span>
              </div>
            {/if}
          {/if}

          <div class="row-body">
            <h2 class="row-title">{recipe.title}</h2>

            {#if preview}
              <p class="row-ingredients">{preview}</p>
            {/if}

            <div class="row-meta">
              {#if recipe.status === 'processing'}
                <span class="meta-accent">解析中</span>
              {:else if recipe.status === 'enriching'}
                <span class="meta-accent">動画から補完中</span>
              {:else if recipe.status === 'failed'}
                <span class="meta-accent">解析失敗</span>
              {/if}

              {#if recipe.cook_time_minutes !== null}
                <span>約{recipe.cook_time_minutes}分</span>
              {/if}

              {#if recipe.is_favorite}
                <span class="meta-accent">お気に入り</span>
              {/if}

              {#if recipe.is_generated_recipe}
                <span>AI再現</span>
              {/if}
            </div>
          </div>
        </button>
      {/each}
    {/if}
  </main>
</div>
