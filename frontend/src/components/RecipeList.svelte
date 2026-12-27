<script lang="ts">
  import { formatServingsLabel } from '../lib/scaling';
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
</script>

<div class="list-view">
  <header class="top-bar">
    <div class="brand-area">
      <div class="brand-mark" aria-hidden="true">
        <svg viewBox="0 0 32 32" width="28" height="28">
          <rect width="32" height="32" rx="9" fill="#E85D2F" />
          <path d="M9 19h14c0 4-3 6.5-7 6.5S9 23 9 19Z" fill="#FAF8F5" />
          <path d="M7.5 18h17a1 1 0 0 1 0 2h-17a1 1 0 0 1 0-2Z" fill="#FFF3EC" />
          <path d="M16 6.5l1.1 3.1 3 1.1-3 1.1L16 15l-1.1-3.2-3-1.1 3-1.1L16 6.5Z" fill="#FFE082" />
        </svg>
      </div>
      <div>
        <h1 class="brand-title">Magician</h1>
        <p class="brand-meta">{totalCount}件のレシピ</p>
      </div>
    </div>

    <div class="top-actions">
      {#if syncState === 'demo'}
        <button
          type="button"
          class="status-pill status-demo"
          onclick={onRefresh}
          title="サーバーとの再接続を試す"
        >
          <span class="pill-dot"></span>
          オフラインデモ表示中
        </button>
      {:else if syncState === 'offline'}
        <button
          type="button"
          class="status-pill status-offline"
          onclick={onRefresh}
          title="タップして再同期"
        >
          オフライン
        </button>
      {:else if syncState === 'syncing'}
        <span class="status-pill status-syncing">
          <span class="pulse-dot"></span>
          同期中
        </span>
      {/if}

      <button type="button" class="btn-primary add-btn" onclick={onOpenIngest}>
        <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round">
          <path d="M10 4v12M4 10h12" />
        </svg>
        追加
      </button>
    </div>
  </header>

  <section class="controls" aria-label="レシピ検索と絞り込み">
    <div class="search-box">
      <svg class="search-icon" viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <circle cx="9" cy="9" r="6" />
        <path d="M13.5 13.5L17 17" />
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
          <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
            <path d="M5.5 5.5l9 9M14.5 5.5l-9 9" />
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
          <svg viewBox="0 0 20 20" width="13" height="13" fill={favoritesOnly ? 'currentColor' : 'none'} stroke="currentColor" stroke-width="1.9" aria-hidden="true">
            <path d="M10 16.5s-6.2-3.9-6.2-8.2A3.6 3.6 0 0 1 10 5.9a3.6 3.6 0 0 1 6.2 2.4c0 4.3-6.2 8.2-6.2 8.2Z" />
          </svg>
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
              <span class="tag-count">{item.count}</span>
            </button>
          {/each}
        </div>
      {/if}
    </div>
  </section>

  <main class="recipe-list">
    {#if recipes.length === 0}
      <div class="empty-card">
        <div class="empty-icon" aria-hidden="true">
          <svg viewBox="0 0 48 48" width="44" height="44" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M10 28h28c0 8-6 13-14 13s-14-5-14-13Z" />
            <path d="M7 28h34" />
            <path d="M24 10l2 5 5 2-5 2-2 5-2-5-5-2 5-2 2-5Z" />
          </svg>
        </div>
        {#if hasActiveFilters}
          <h2>条件に合うレシピが見つかりません</h2>
          <p>検索キーワードやタグを変えてもう一度お試しください。</p>
          <button type="button" class="btn-secondary" onclick={clearAllFilters}>
            絞り込みをリセット
          </button>
        {:else}
          <h2>まだレシピがありません</h2>
          <p>Instagramの投稿URLやキャプション、写真から最初のレシピを登録しましょう。</p>
          <button type="button" class="btn-primary" onclick={onOpenIngest}>
            ＋ レシピを追加する
          </button>
        {/if}
      </div>
    {:else}
      {#each recipes as recipe (recipe.id)}
        <article class="recipe-card">
          <button
            type="button"
            class="card-body"
            onclick={() => onSelectRecipe(recipe.id)}
          >
            <div class="card-badges">
              {#if recipe.status === 'processing'}
                <span class="badge badge-processing">
                  <span class="pulse-dot"></span>
                  解析中...
                </span>
              {:else if recipe.status === 'enriching'}
                <span class="badge badge-enriching">
                  <span class="pulse-dot"></span>
                  動画から補完中
                </span>
              {:else if recipe.status === 'failed'}
                <span class="badge badge-failed">解析失敗</span>
              {/if}

              {#if recipe.is_generated_recipe}
                <span class="badge badge-ai">AI再現</span>
              {/if}
            </div>

            <h2 class="card-title">{recipe.title}</h2>

            {#if recipe.summary}
              <p class="card-summary">{recipe.summary}</p>
            {/if}

            <div class="card-meta">
              {#if recipe.cook_time_minutes !== null}
                <span class="meta-item">
                  <svg viewBox="0 0 20 20" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
                    <circle cx="10" cy="10" r="7" />
                    <path d="M10 6.5V10l2.5 1.8" stroke-linecap="round" />
                  </svg>
                  {recipe.cook_time_minutes}分
                </span>
              {/if}
              <span class="meta-item">
                <svg viewBox="0 0 20 20" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
                  <circle cx="10" cy="6.5" r="3" />
                  <path d="M4.5 16c.8-2.8 3-4.2 5.5-4.2s4.7 1.4 5.5 4.2" stroke-linecap="round" />
                </svg>
                {formatServingsLabel(recipe.servings)}
              </span>
              {#if recipe.ingredients.length > 0}
                <span class="meta-item">材料{recipe.ingredients.length}種</span>
              {/if}
            </div>

            {#if recipe.tags.length > 0}
              <div class="card-tags">
                {#each recipe.tags.slice(0, 4) as tag (tag)}
                  <span class="mini-tag">#{tag}</span>
                {/each}
              </div>
            {/if}
          </button>

          <button
            type="button"
            class={recipe.is_favorite ? 'fav-btn is-fav' : 'fav-btn'}
            aria-label={recipe.is_favorite ? `${recipe.title}をお気に入りから外す` : `${recipe.title}をお気に入りに追加`}
            aria-pressed={recipe.is_favorite}
            onclick={() => onToggleFavorite(recipe.id)}
          >
            <svg viewBox="0 0 24 24" width="22" height="22" fill={recipe.is_favorite ? 'currentColor' : 'none'} stroke="currentColor" stroke-width="2" stroke-linejoin="round">
              <path d="M12 20.4s-7.5-4.7-7.5-10A4.4 4.4 0 0 1 12 7.5a4.4 4.4 0 0 1 7.5 2.9c0 5.3-7.5 10-7.5 10Z" />
            </svg>
          </button>
        </article>
      {/each}
    {/if}
  </main>
</div>
