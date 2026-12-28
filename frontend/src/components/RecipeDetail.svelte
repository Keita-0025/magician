<script lang="ts">
  import { onDestroy } from 'svelte';
  import { isSafeCoverImageUrl } from '../lib/imageCompress';
  import {
    clampServings,
    formatScaledAmount,
    formatServingsLabel,
    scaleAmount,
  } from '../lib/scaling';
  import type { Ingredient, Recipe, RecipeChecklistState } from '../lib/types';
  import { createWakeLockManager } from '../lib/wakeLock';

  interface Props {
    recipe: Recipe;
    checklist: RecipeChecklistState;
    onBack: () => void;
    onEdit: () => void;
    onToggleFavorite: (id: string) => void;
    onSaveMemo: (id: string, memo: string) => Promise<boolean>;
    onDelete: (id: string) => Promise<void>;
    onToggleIngredient: (recipeId: string, index: number) => void;
    onResetIngredients: (recipeId: string) => void;
    onToggleStep: (recipeId: string, order: number) => void;
    onResetSteps: (recipeId: string) => void;
    onNotify: (message: string) => void;
  }

  let {
    recipe,
    checklist,
    onBack,
    onEdit,
    onToggleFavorite,
    onSaveMemo,
    onDelete,
    onToggleIngredient,
    onResetIngredients,
    onToggleStep,
    onResetSteps,
    onNotify,
  }: Props = $props();

  let targetServings = $state(2);
  let servingsCustomized = $state(false);
  let memoDraft = $state('');
  let memoEdited = $state(false);
  let memoSaving = $state(false);
  let memoSaved = $state(false);
  let confirmDelete = $state(false);
  let deleting = $state(false);
  let showAiNote = $state(false);

  let lastRecipeId = '';
  $effect(() => {
    const id = recipe.id;
    const nextServings = clampServings(recipe.servings || 2);
    const nextMemo = recipe.memo ?? '';

    if (id !== lastRecipeId) {
      lastRecipeId = id;
      servingsCustomized = false;
      memoEdited = false;
      targetServings = nextServings;
      memoDraft = nextMemo;
      memoSaved = false;
      confirmDelete = false;
      showAiNote = false;
      return;
    }

    if (!servingsCustomized) {
      targetServings = nextServings;
    }
    if (!memoEdited) {
      memoDraft = nextMemo;
    }
  });

  const wakeLock = createWakeLockManager();
  let wakeLockActive = $state(false);
  const unsubscribeWakeLock = wakeLock.subscribe((active) => {
    wakeLockActive = active;
  });

  onDestroy(() => {
    unsubscribeWakeLock();
    void wakeLock.destroy();
  });

  async function handleToggleWakeLock(): Promise<void> {
    if (!wakeLock.supported) {
      onNotify('このブラウザは画面ON固定に対応していません');
      return;
    }
    const wasOn = wakeLock.isDesired() || wakeLock.isActive();
    const next = await wakeLock.toggle();
    if (wasOn) {
      onNotify('画面ON固定をオフにしました');
    } else if (next) {
      onNotify('画面ON固定をオンにしました');
    } else {
      onNotify('画面ON固定を有効にできませんでした');
    }
  }

  function stepServings(delta: number): void {
    servingsCustomized = true;
    targetServings = clampServings(targetServings + delta);
  }

  function resetServings(): void {
    servingsCustomized = false;
    targetServings = baseServings;
  }

  const baseServings = $derived(clampServings(recipe.servings || 2));
  const isServingsChanged = $derived(Math.abs(targetServings - baseServings) > 0.01);

  const safeCoverUrl = $derived(
    isSafeCoverImageUrl(recipe.cover_image) ? recipe.cover_image!.trim() : null,
  );

  const safeSourceUrl = $derived.by(() => {
    if (!recipe.source_url) return null;
    try {
      const parsed = new URL(recipe.source_url);
      if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
        return parsed.toString();
      }
      return null;
    } catch {
      return null;
    }
  });

  const isVideoSource = $derived(
    safeSourceUrl !== null &&
      /\/reels?\/|youtube\.com|youtu\.be|tiktok\.com/i.test(safeSourceUrl),
  );

  const coverSourceLabel = $derived(isVideoSource ? '元の動画を見る' : '元の投稿を見る');

  interface DisplayIngredientRow {
    ingredient: Ingredient;
    index: number;
    checked: boolean;
    amountText: string;
  }

  interface GroupedIngredients {
    groupName: string | null;
    items: DisplayIngredientRow[];
  }

  const checkedIngredientSet = $derived(
    new Set(checklist.recipeId === recipe.id ? checklist.checkedIngredients : []),
  );

  const completedStepSet = $derived(
    new Set(checklist.recipeId === recipe.id ? checklist.completedSteps : []),
  );

  const ingredientGroups = $derived.by<GroupedIngredients[]>(() => {
    const groups: GroupedIngredients[] = [];
    const map = new Map<string, GroupedIngredients>();

    recipe.ingredients.forEach((ingredient, index) => {
      const normalizedGroup = ingredient.group?.trim() || null;
      const key = normalizedGroup ?? '__default__';
      let bucket = map.get(key);
      if (!bucket) {
        bucket = { groupName: normalizedGroup, items: [] };
        map.set(key, bucket);
        groups.push(bucket);
      }
      const scaled = scaleAmount(ingredient.amount, baseServings, targetServings);
      bucket.items.push({
        ingredient,
        index,
        checked: checkedIngredientSet.has(index),
        amountText: formatScaledAmount(scaled),
      });
    });

    return groups;
  });

  const hasNamedGroups = $derived(
    ingredientGroups.some((group) => group.groupName !== null),
  );

  const sortedSteps = $derived(
    [...recipe.steps]
      .sort((a, b) => a.order - b.order)
      .map((step) => ({
        ...step,
        done: completedStepSet.has(step.order),
      })),
  );

  const checkedIngredientCount = $derived(
    recipe.ingredients.reduce(
      (acc, _item, index) => (checkedIngredientSet.has(index) ? acc + 1 : acc),
      0,
    ),
  );

  const completedStepCount = $derived(
    sortedSteps.reduce((acc, step) => (step.done ? acc + 1 : acc), 0),
  );

  const memoDirty = $derived(memoDraft !== (recipe.memo ?? ''));

  async function handleSaveMemo(): Promise<void> {
    memoSaving = true;
    memoSaved = false;
    try {
      const ok = await onSaveMemo(recipe.id, memoDraft);
      if (ok) {
        memoEdited = false;
        memoSaved = true;
      } else {
        onNotify('メモを保存できませんでした');
      }
    } catch {
      onNotify('メモの保存に失敗しました');
    } finally {
      memoSaving = false;
    }
  }

  async function handleConfirmDelete(): Promise<void> {
    deleting = true;
    try {
      await onDelete(recipe.id);
    } finally {
      deleting = false;
    }
  }
</script>

<div class="detail-view">
  <header class="sticky-bar">
    <button type="button" class="back-btn" onclick={onBack}>
      <svg viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M12.5 4.5L7 10l5.5 5.5" />
      </svg>
      <span>一覧</span>
    </button>

    <div class="bar-right">
      <button type="button" class="bar-edit-btn" onclick={onEdit}>
        <svg viewBox="0 0 20 20" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M13.8 3.6l2.6 2.6-9.2 9.2-3.4.8.8-3.4 9.2-9.2Z" />
        </svg>
        <span>編集</span>
      </button>

      <button
        type="button"
        class={recipe.is_favorite ? 'icon-btn is-fav' : 'icon-btn'}
        aria-label={recipe.is_favorite ? 'お気に入り解除' : 'お気に入りに追加'}
        aria-pressed={recipe.is_favorite}
        onclick={() => onToggleFavorite(recipe.id)}
      >
        <svg viewBox="0 0 24 24" width="21" height="21" fill={recipe.is_favorite ? 'currentColor' : 'none'} stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M12 20.2s-7.4-4.6-7.4-9.8A4.3 4.3 0 0 1 12 7.6a4.3 4.3 0 0 1 7.4 2.8c0 5.2-7.4 9.8-7.4 9.8Z" />
        </svg>
      </button>
    </div>
  </header>

  {#if recipe.status === 'processing'}
    <div class="status-notice" role="status">
      <span class="status-dot"></span>
      <span>AIがレシピを解析中です。完了すると自動で更新されます。</span>
    </div>
  {:else if recipe.status === 'enriching'}
    <div class="status-notice" role="status">
      <span class="status-dot"></span>
      <span>動画から詳細を補完中です。完了すると火加減やコツが更新されます。</span>
    </div>
  {:else if recipe.status === 'failed'}
    <div class="status-notice is-failed" role="alert">
      <span>解析に失敗しました：{recipe.error_message || '投稿内容からレシピを読み取れませんでした。'}</span>
    </div>
  {/if}

  <main class="detail-main">
    {#if safeCoverUrl}
      <div class="detail-cover">
        <img
          src={safeCoverUrl}
          alt={recipe.title}
          class="detail-cover-img"
          decoding="async"
        />
        {#if safeSourceUrl}
          <a
            href={safeSourceUrl}
            target="_blank"
            rel="noopener noreferrer"
            class="cover-source-pill"
          >
            <svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M6.5 3.5H4a1.5 1.5 0 0 0-1.5 1.5v7A1.5 1.5 0 0 0 4 13.5h7a1.5 1.5 0 0 0 1.5-1.5V9.5" />
              <path d="M9.5 2.5h4v4M13.5 2.5L7.5 8.5" />
            </svg>
            <span>{coverSourceLabel}</span>
          </a>
        {/if}
      </div>
    {/if}

    <section class="detail-header-section">
      <h1 class="recipe-title">{recipe.title}</h1>

      {#if recipe.summary}
        <p class="recipe-summary">{recipe.summary}</p>
      {/if}

      <div class="detail-meta-row">
        {#if recipe.cook_time_minutes !== null}
          <span class="detail-meta-item">
            <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <circle cx="8" cy="8" r="5.8" />
              <path d="M8 5.2V8l2 1.4" />
            </svg>
            <span>{recipe.cook_time_minutes}分</span>
          </span>
        {/if}

        {#each recipe.tags as tag (tag)}
          <span class="detail-tag">#{tag}</span>
        {/each}

        <button
          type="button"
          class={wakeLockActive ? 'wakelock-toggle active' : 'wakelock-toggle'}
          aria-pressed={wakeLockActive}
          onclick={handleToggleWakeLock}
        >
          <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <circle cx="8" cy="8" r="2.6" />
            <path d="M8 2v1.6M8 12.4V14M2 8h1.6M12.4 8H14M3.8 3.8l1.1 1.1M11.1 11.1l1.1 1.1M12.2 3.8l-1.1 1.1M4.9 11.1l-1.1 1.1" />
          </svg>
          <span>画面ON固定</span>
        </button>

        {#if recipe.is_generated_recipe}
          <button
            type="button"
            class="ai-text-toggle"
            aria-expanded={showAiNote}
            onclick={() => (showAiNote = !showAiNote)}
          >
            AI再現
          </button>
        {/if}
      </div>

      {#if recipe.is_generated_recipe && showAiNote}
        <p class="ai-note-inline">
          元の投稿に詳しい分量の記載が少なかったため、写真やキャプションからAIが再現したレシピです。お好みに合わせて味を調整してください。
        </p>
      {/if}

      {#if (!safeCoverUrl && safeSourceUrl) || (!safeSourceUrl && recipe.source_author?.trim())}
        <div class="detail-source-inline">
          {#if !safeCoverUrl && safeSourceUrl}
            <a
              href={safeSourceUrl}
              target="_blank"
              rel="noopener noreferrer"
              class="quiet-source-link"
            >
              <svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M6.5 3.5H4a1.5 1.5 0 0 0-1.5 1.5v7A1.5 1.5 0 0 0 4 13.5h7a1.5 1.5 0 0 0 1.5-1.5V9.5" />
                <path d="M9.5 2.5h4v4M13.5 2.5L7.5 8.5" />
              </svg>
              <span>
                {recipe.source_author?.trim() ? `${recipe.source_author.trim()} の投稿を見る` : coverSourceLabel}
              </span>
            </a>
          {:else if recipe.source_author?.trim()}
            <span class="quiet-source-text">出典: {recipe.source_author.trim()}</span>
          {/if}
        </div>
      {/if}
    </section>

    <section class="detail-section" aria-label="材料">
      <div class="section-head ingredients-head">
        <div class="section-head-left">
          <h2 class="section-title">材料</h2>
          {#if checkedIngredientCount > 0}
            <span class="section-counter">{checkedIngredientCount}/{recipe.ingredients.length}</span>
            <button
              type="button"
              class="quiet-action"
              onclick={() => onResetIngredients(recipe.id)}
            >
              リセット
            </button>
          {/if}
        </div>

        <div class="inline-scaler" aria-label="人数調整">
          {#if isServingsChanged}
            <button
              type="button"
              class="scaler-reset-btn"
              onclick={resetServings}
            >
              戻す
            </button>
          {/if}
          <button
            type="button"
            class="scaler-btn"
            aria-label="人数を減らす"
            disabled={targetServings <= 0.5}
            onclick={() => stepServings(-0.5)}
          >
            <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
              <path d="M3.5 8h9" />
            </svg>
          </button>
          <span class="scaler-label" aria-live="polite">
            {formatServingsLabel(targetServings)}
          </span>
          <button
            type="button"
            class="scaler-btn"
            aria-label="人数を増やす"
            disabled={targetServings >= 20}
            onclick={() => stepServings(0.5)}
          >
            <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
              <path d="M8 3.5v9M3.5 8h9" />
            </svg>
          </button>
        </div>
      </div>

      {#if recipe.ingredients.length === 0}
        <p class="empty-inline">材料情報はまだ登録されていません。</p>
      {:else}
        <div class="ingredient-groups">
          {#each ingredientGroups as group (group.groupName ?? '__default__')}
            <div class="ing-group">
              {#if hasNamedGroups}
                <h3 class="group-label">{group.groupName ?? '基本の材料'}</h3>
              {/if}

              <ul class="ing-list">
                {#each group.items as item (item.index)}
                  <li class="ing-item">
                    <button
                      type="button"
                      class={item.checked ? 'ing-row checked' : 'ing-row'}
                      aria-pressed={item.checked}
                      onclick={() => onToggleIngredient(recipe.id, item.index)}
                    >
                      <span class={item.checked ? 'checkbox-box checked' : 'checkbox-box'} aria-hidden="true">
                        {#if item.checked}
                          <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round">
                            <path d="M3.5 8.4l2.9 3 6.1-6.5" />
                          </svg>
                        {/if}
                      </span>

                      <span class="ing-main">
                        <span class="ing-name">{item.ingredient.name}</span>
                        {#if item.ingredient.note}
                          <span class="ing-note">{item.ingredient.note}</span>
                        {/if}
                      </span>

                      <span class="ing-amount">
                        {#if item.amountText}
                          <strong>{item.amountText}</strong>
                        {/if}
                        {#if item.ingredient.unit}
                          <span class="ing-unit">{item.ingredient.unit}</span>
                        {/if}
                      </span>
                    </button>
                  </li>
                {/each}
              </ul>
            </div>
          {/each}
        </div>
      {/if}
    </section>

    <section class="detail-section" aria-label="作り方">
      <div class="section-head">
        <div class="section-head-left">
          <h2 class="section-title">作り方</h2>
          {#if sortedSteps.length > 0 && completedStepCount > 0}
            <span class="section-counter">{completedStepCount}/{sortedSteps.length}</span>
          {/if}
        </div>

        {#if completedStepCount > 0}
          <button
            type="button"
            class="quiet-action"
            onclick={() => onResetSteps(recipe.id)}
          >
            リセット
          </button>
        {/if}
      </div>

      {#if sortedSteps.length === 0}
        <p class="empty-inline">手順情報はまだ登録されていません。</p>
      {:else}
        <ol class="steps-list">
          {#each sortedSteps as step (step.order)}
            <li class="step-item">
              <button
                type="button"
                class={step.done ? 'step-row done' : 'step-row'}
                aria-pressed={step.done}
                onclick={() => onToggleStep(recipe.id, step.order)}
              >
                <span class={step.done ? 'step-num done' : 'step-num'} aria-hidden="true">
                  {#if step.done}
                    <svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round">
                      <path d="M3.5 8.4l2.9 3 6.1-6.5" />
                    </svg>
                  {:else}
                    {step.order}
                  {/if}
                </span>

                <span class="step-body">
                  <span class="step-text">{step.instruction}</span>
                  {#if step.tip}
                    <span class="step-tip">
                      <span class="step-tip-label">コツ</span>
                      <span>{step.tip}</span>
                    </span>
                  {/if}
                </span>
              </button>
            </li>
          {/each}
        </ol>
      {/if}
    </section>

    <section class="detail-section" aria-label="マイメモ">
      <div class="section-head">
        <h2 class="section-title">マイメモ</h2>
        {#if memoSaved && !memoDirty}
          <span class="saved-label">保存しました</span>
        {/if}
      </div>

      <textarea
        class="input-control memo-textarea"
        rows="3"
        placeholder="味のアレンジや次回の調整メモを残せます"
        aria-label="レシピのメモ"
        bind:value={memoDraft}
        oninput={() => {
          memoEdited = true;
          memoSaved = false;
        }}
      ></textarea>

      <div class="memo-actions">
        <button
          type="button"
          class="btn-primary memo-save-btn"
          disabled={!memoDirty || memoSaving}
          onclick={handleSaveMemo}
        >
          {memoSaving ? '保存中...' : 'メモを保存'}
        </button>
      </div>
    </section>

    <section class="detail-section danger-section" aria-label="レシピの削除">
      {#if !confirmDelete}
        <button
          type="button"
          class="delete-trigger"
          onclick={() => (confirmDelete = true)}
        >
          このレシピを削除する
        </button>
      {:else}
        <div class="delete-confirm" role="alert">
          <p>「{recipe.title}」を削除しますか？元には戻せません。</p>
          <div class="delete-confirm-actions">
            <button
              type="button"
              class="btn-secondary"
              disabled={deleting}
              onclick={() => (confirmDelete = false)}
            >
              キャンセル
            </button>
            <button
              type="button"
              class="btn-danger"
              disabled={deleting}
              onclick={handleConfirmDelete}
            >
              {deleting ? '削除中...' : '削除する'}
            </button>
          </div>
        </div>
      {/if}
    </section>
  </main>
</div>
