<script lang="ts">
  import { isSafeCoverImageUrl } from '../lib/imageCompress';
  import { formatServingsLabel } from '../lib/scaling';
  import type { SyncState } from '../lib/store.svelte';
  import type { Recipe, TagCount } from '../lib/types';

  interface Props {
    recipes: Recipe[];
    totalCount: number;
    tags: TagCount[];
    query: string;
    activeTag: string | null;
    favoritesOnly: boolean;
    syncState: SyncState;
    onQueryChange: (value: string) => void;
    onTagSelect: (tag: string | null) => void;
    onFavoritesToggle: (only: boolean) => void;
    onSelectRecipe: (id: string) => void;
    onToggleFavorite: (id: string) => void;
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
    onQueryChange,
    onTagSelect,
    onFavoritesToggle,
    onSelectRecipe,
    onToggleFavorite,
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

  function getIngredientsPreview(recipe: Recipe): string {
    const seen = new Set<string>();
    const names: string[] = [];
    for (const item of recipe.ingredients) {
      const name = item.name.trim();
      if (name && !seen.has(name)) {
        seen.add(name);
        names.push(name);
        if (names.length >= 5) break;
      }
    }
    if (names.length > 0) {
      return names.join('・');
    }
    return recipe.summary.trim();
  }

  const displayRows = $derived(
    recipes.map((recipe) => ({
      recipe,
      coverUrl: isSafeCoverImageUrl(recipe.cover_image)
        ? recipe.cover_image!.trim()
        : null,
      previewText: getIngredientsPreview(recipe),
    })),
  );
</script>

<div class="list-view">
  <header class="list-header">
    <div class="brand-area">
      <h1 class="brand-title">Magician</h1>
      <span class="brand-count">{totalCount}件</span>
    </div>

    <div class="top-actions">
      {#if syncState === 'demo'}
        <button
          type="button"
          class="sync-indicator"
          onclick={onRefresh}
          title="サーバーとの再接続を試す"
        >
          デモ
        </button>
      {:else if syncState === 'offline'}
        <button
          type="button"
          class="sync-indicator"
          onclick={onRefresh}
          title="タップして再同期"
        >
          オフライン
        </button>
      {:else if syncState === 'syncing'}
        <span class="sync-indicator is-syncing">
          <span class="status-dot"></span>
          同期中
        </span>
      {/if}

      <button type="button" class="btn-primary add-btn" onclick={onOpenIngest}>
        <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" aria-hidden="true">
          <path d="M8 3.2v9.6M3.2 8h9.6" />
        </svg>
        <span>追加</span>
      </button>
    </div>
  </header>

  <section class="controls" aria-label="レシピ検索と絞り込み">
    <div class="search-box">
      <svg class="search-icon" viewBox="0 0 20 20" width="17" height="17" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <circle cx="9" cy="9" r="5.8" />
        <path d="M13.3 13.3L16.8 16.8" />
      </svg>
      <input
        type="search"
        class="search-input"
        placeholder="料理名・材料・タグで検索"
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
          <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
            <path d="M4.2 4.2l7.6 7.6M11.8 4.2l-7.6 7.6" />
          </svg>
        </button>
      {/if}
    </div>

    <div class="filter-row">
      <div class="segmented" role="group" aria-label="表示切替">
        <button
          type="button"
          class={!favoritesOnly ? 'seg-btn active' : 'seg-btn'}
          aria-pressed={!favoritesOnly}
          onclick={() => onFavoritesToggle(false)}
        >
          すべて
        </button>
        <button
          type="button"
          class={favoritesOnly ? 'seg-btn active' : 'seg-btn'}
          aria-pressed={favoritesOnly}
          onclick={() => onFavoritesToggle(true)}
        >
          お気に入り
        </button>
      </div>

      {#if tags.length > 0}
        <div class="tag-scroll" role="group" aria-label="タグフィルタ">
          {#each tags as item (item.tag)}
            <button
              type="button"
              class={activeTag === item.tag ? 'tag-chip active' : 'tag-chip'}
              aria-pressed={activeTag === item.tag}
              onclick={() => onTagSelect(activeTag === item.tag ? null : item.tag)}
            >
              <span>#{item.tag}</span>
            </button>
          {/each}
        </div>
      {/if}
    </div>
  </section>

  <main class="recipe-list">
    {#if recipes.length === 0}
      <div class="empty-state">
        {#if hasActiveFilters}
          <h2>条件に合うレシピが見つかりません</h2>
          <p>検索キーワードやタグを変えてもう一度お試しください。</p>
          <button type="button" class="btn-secondary" onclick={clearAllFilters}>
            絞り込みをリセット
          </button>
        {:else}
          <h2>まだレシピがありません</h2>
          <p>URLやキャプション、写真から最初のレシピを登録できます。</p>
          <button type="button" class="btn-primary" onclick={onOpenIngest}>
            <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" aria-hidden="true">
              <path d="M8 3.2v9.6M3.2 8h9.6" />
            </svg>
            <span>レシピを追加する</span>
          </button>
        {/if}
      </div>
    {:else}
      {#each displayRows as { recipe, coverUrl, previewText } (recipe.id)}
        <article class="recipe-row">
          <button
            type="button"
            class="recipe-row-main"
            onclick={() => onSelectRecipe(recipe.id)}
          >
            {#if coverUrl}
              <img
                src={coverUrl}
                alt=""
                class="recipe-thumb"
                width="72"
                height="72"
                loading="lazy"
                decoding="async"
              />
            {/if}

            <div class="recipe-row-text">
              {#if recipe.status !== 'ready'}
                <span class={recipe.status === 'failed' ? 'row-status is-failed' : 'row-status'}>
                  {#if recipe.status === 'processing'}
                    <span class="status-dot"></span>
                    解析中...
                  {:else if recipe.status === 'enriching'}
                    <span class="status-dot"></span>
                    動画から補完中
                  {:else if recipe.status === 'failed'}
                    解析失敗
                  {/if}
                </span>
              {/if}

              <h2 class="row-title">{recipe.title}</h2>

              {#if previewText}
                <p class="row-preview">{previewText}</p>
              {/if}

              <div class="row-meta">
                {#if recipe.cook_time_minutes !== null}
                  <span class="row-meta-item">
                    <svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <circle cx="8" cy="8" r="5.8" />
                      <path d="M8 5.2V8l2 1.4" />
                    </svg>
                    <span>{recipe.cook_time_minutes}分</span>
                  </span>
                {/if}

                <span class="row-meta-item">{formatServingsLabel(recipe.servings)}</span>

                {#if recipe.is_generated_recipe}
                  <span class="row-meta-item">AI再現</span>
                {/if}
              </div>
            </div>
          </button>

          <button
            type="button"
            class={recipe.is_favorite ? 'fav-btn is-fav' : 'fav-btn'}
            aria-label={recipe.is_favorite
              ? `${recipe.title}をお気に入りから外す`
              : `${recipe.title}をお気に入りに追加`}
            aria-pressed={recipe.is_favorite}
            onclick={() => onToggleFavorite(recipe.id)}
          >
            <svg viewBox="0 0 24 24" width="20" height="20" fill={recipe.is_favorite ? 'currentColor' : 'none'} stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M12 20.2s-7.4-4.6-7.4-9.8A4.3 4.3 0 0 1 12 7.6a4.3 4.3 0 0 1 7.4 2.8c0 5.2-7.4 9.8-7.4 9.8Z" />
            </svg>
          </button>
        </article>
      {/each}
    {/if}
  </main>
</div>
