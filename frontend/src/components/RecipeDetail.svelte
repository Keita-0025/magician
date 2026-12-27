<script lang="ts">
  import { onDestroy } from 'svelte';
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

  // Sync local cooking controls when opening a different recipe or receiving server updates.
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

  // Wake Lock manager scoped to the cooking detail screen.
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
      onNotify('このブラウザは画面消灯防止に対応していません');
      return;
    }
    const wasOn = wakeLock.isDesired() || wakeLock.isActive();
    const next = await wakeLock.toggle();
    if (wasOn) {
      onNotify('画面消灯防止をオフにしました');
    } else if (next) {
      onNotify('画面消灯防止をオンにしました');
    } else {
      onNotify('画面消灯防止を有効にできませんでした');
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

  const stepProgressPercent = $derived(
    sortedSteps.length > 0
      ? Math.round((completedStepCount / sortedSteps.length) * 100)
      : 0,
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
      <svg viewBox="0 0 20 20" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M12.5 4.5L7 10l5.5 5.5" />
      </svg>
      一覧
    </button>

    <div class="bar-right">
      <button
        type="button"
        class={wakeLockActive ? 'wakelock-btn active' : 'wakelock-btn'}
        aria-pressed={wakeLockActive}
        onclick={handleToggleWakeLock}
      >
        <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <circle cx="10" cy="10" r="3.2" />
          <path d="M10 2.5v2M10 15.5v2M2.5 10h2M15.5 10h2M4.7 4.7l1.4 1.4M13.9 13.9l1.4 1.4M15.3 4.7l-1.4 1.4M6.1 13.9l-1.4 1.4" />
        </svg>
        <span>画面消灯防止 {wakeLockActive ? 'ON' : 'OFF'}</span>
      </button>

      <button
        type="button"
        class={recipe.is_favorite ? 'icon-btn is-fav' : 'icon-btn'}
        aria-label={recipe.is_favorite ? 'お気に入り解除' : 'お気に入りに追加'}
        aria-pressed={recipe.is_favorite}
        onclick={() => onToggleFavorite(recipe.id)}
      >
        <svg viewBox="0 0 24 24" width="22" height="22" fill={recipe.is_favorite ? 'currentColor' : 'none'} stroke="currentColor" stroke-width="2" stroke-linejoin="round">
          <path d="M12 20.4s-7.5-4.7-7.5-10A4.4 4.4 0 0 1 12 7.5a4.4 4.4 0 0 1 7.5 2.9c0 5.3-7.5 10-7.5 10Z" />
        </svg>
      </button>
    </div>
  </header>

  <main class="detail-content">
    {#if recipe.status === 'processing'}
      <div class="status-banner banner-processing" role="status">
        <span class="pulse-dot"></span>
        <div>
          <strong>AIがレシピを解析中です</strong>
          <p>材料と手順の整理が終わりしだい自動で表示が更新されます。</p>
        </div>
      </div>
    {:else if recipe.status === 'enriching'}
      <div class="status-banner banner-enriching" role="status">
        <span class="pulse-dot"></span>
        <div>
          <strong>動画から詳細を補完中</strong>
          <p>先に整理できたレシピを表示しています。完了すると火加減やコツが自動更新されます。</p>
        </div>
      </div>
    {:else if recipe.status === 'failed'}
      <div class="status-banner banner-failed" role="alert">
        <div>
          <strong>解析を完了できませんでした</strong>
          <p>{recipe.error_message || '投稿内容からレシピを読み取れませんでした。'}</p>
        </div>
      </div>
    {/if}

    <section class="hero-card">
      <div class="hero-badges">
        {#if recipe.cook_time_minutes !== null}
          <span class="hero-meta-chip">
            <svg viewBox="0 0 20 20" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
              <circle cx="10" cy="10" r="7" />
              <path d="M10 6.5V10l2.5 1.8" stroke-linecap="round" />
            </svg>
            約{recipe.cook_time_minutes}分
          </span>
        {/if}

        <span class="hero-meta-chip">基本 {formatServingsLabel(baseServings)}</span>

        {#if recipe.is_generated_recipe}
          <button
            type="button"
            class="badge badge-ai ai-toggle"
            aria-expanded={showAiNote}
            onclick={() => (showAiNote = !showAiNote)}
          >
            AI再現レシピ
          </button>
        {/if}
      </div>

      {#if recipe.is_generated_recipe && showAiNote}
        <p class="ai-note">
          元の投稿に詳しい分量の記載が少なかったため、料理写真・動画・キャプションからAIが再現したレシピです。お好みに合わせて味を調整してください。
        </p>
      {/if}

      <h1 class="recipe-title">{recipe.title}</h1>

      {#if recipe.summary}
        <p class="recipe-summary">{recipe.summary}</p>
      {/if}

      {#if recipe.tags.length > 0}
        <div class="hero-tags">
          {#each recipe.tags as tag (tag)}
            <span class="mini-tag">#{tag}</span>
          {/each}
        </div>
      {/if}

      {#if safeSourceUrl || recipe.source_author}
        <div class="source-row">
          {#if safeSourceUrl}
            <a
              href={safeSourceUrl}
              target="_blank"
              rel="noopener noreferrer"
              class="source-link"
            >
              <svg viewBox="0 0 20 20" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true">
                <rect x="3" y="3" width="14" height="14" rx="4" />
                <circle cx="10" cy="10" r="3.2" />
                <circle cx="14.2" cy="5.8" r="0.8" fill="currentColor" stroke="none" />
              </svg>
              <span>
                {recipe.source_author ? `${recipe.source_author} の投稿を見る` : '元の投稿を開く'}
              </span>
              <svg viewBox="0 0 20 20" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M7 13L13 7M8.5 7H13v4.5" />
              </svg>
            </a>
          {:else if recipe.source_author}
            <span class="source-static">出典: {recipe.source_author}</span>
          {/if}
        </div>
      {/if}
    </section>

    <section class="panel scaler-panel" aria-label="人数スケーラー">
      <div class="panel-head">
        <h2 class="panel-title">分量を人数に合わせる</h2>
        {#if isServingsChanged}
          <button
            type="button"
            class="text-action"
            onclick={resetServings}
          >
            {formatServingsLabel(baseServings)}に戻す
          </button>
        {/if}
      </div>

      <div class="stepper">
        <button
          type="button"
          class="step-btn"
          aria-label="人数を減らす"
          disabled={targetServings <= 0.5}
          onclick={() => stepServings(-0.5)}
        >
          <svg viewBox="0 0 20 20" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round">
            <path d="M5 10h10" />
          </svg>
        </button>

        <div class="stepper-value" aria-live="polite">
          <strong>{formatServingsLabel(targetServings)}</strong>
          {#if isServingsChanged}
            <span class="ratio-hint">
              ×{(Math.round((targetServings / baseServings) * 100) / 100).toString()}
            </span>
          {/if}
        </div>

        <button
          type="button"
          class="step-btn"
          aria-label="人数を増やす"
          disabled={targetServings >= 20}
          onclick={() => stepServings(0.5)}
        >
          <svg viewBox="0 0 20 20" width="20" height="20" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round">
            <path d="M10 5v10M5 10h10" />
          </svg>
        </button>
      </div>
    </section>

    <section class="panel" aria-label="材料と買い物チェックリスト">
      <div class="panel-head">
        <div class="panel-title-group">
          <h2 class="panel-title">材料</h2>
          {#if recipe.ingredients.length > 0}
            <span class={checkedIngredientCount === recipe.ingredients.length ? 'counter-pill all-done' : 'counter-pill'}>
              {checkedIngredientCount} / {recipe.ingredients.length} チェック済
            </span>
          {/if}
        </div>

        {#if checkedIngredientCount > 0}
          <button
            type="button"
            class="text-action"
            onclick={() => onResetIngredients(recipe.id)}
          >
            リセット
          </button>
        {/if}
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
                  <li>
                    <button
                      type="button"
                      class={item.checked ? 'ing-row checked' : 'ing-row'}
                      aria-pressed={item.checked}
                      onclick={() => onToggleIngredient(recipe.id, item.index)}
                    >
                      <span class={item.checked ? 'checkbox-box checked' : 'checkbox-box'} aria-hidden="true">
                        {#if item.checked}
                          <svg viewBox="0 0 16 16" width="13" height="13" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
                            <path d="M3.2 8.4l3 3.1 6.6-6.8" />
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

    <section class="panel" aria-label="作り方">
      <div class="panel-head">
        <div class="panel-title-group">
          <h2 class="panel-title">作り方</h2>
          {#if sortedSteps.length > 0}
            <span class={completedStepCount === sortedSteps.length ? 'counter-pill all-done' : 'counter-pill'}>
              {completedStepCount} / {sortedSteps.length} 完了
            </span>
          {/if}
        </div>

        {#if completedStepCount > 0}
          <button
            type="button"
            class="text-action"
            onclick={() => onResetSteps(recipe.id)}
          >
            リセット
          </button>
        {/if}
      </div>

      {#if sortedSteps.length > 0}
        <div class="progress-track" aria-hidden="true">
          <div class="progress-fill" style:width={`${stepProgressPercent}%`}></div>
        </div>
      {/if}

      {#if sortedSteps.length === 0}
        <p class="empty-inline">手順情報はまだ登録されていません。</p>
      {:else}
        <ol class="steps-list">
          {#each sortedSteps as step (step.order)}
            <li>
              <button
                type="button"
                class={step.done ? 'step-card done' : 'step-card'}
                aria-pressed={step.done}
                onclick={() => onToggleStep(recipe.id, step.order)}
              >
                <span class={step.done ? 'step-num done' : 'step-num'} aria-hidden="true">
                  {#if step.done}
                    <svg viewBox="0 0 16 16" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round">
                      <path d="M3.2 8.4l3 3.1 6.6-6.8" />
                    </svg>
                  {:else}
                    {step.order}
                  {/if}
                </span>

                <span class="step-body">
                  <span class="step-text">{step.instruction}</span>
                  {#if step.tip}
                    <span class="step-tip">
                      <strong>コツ:</strong> {step.tip}
                    </span>
                  {/if}
                </span>
              </button>
            </li>
          {/each}
        </ol>
      {/if}
    </section>

    <section class="panel" aria-label="マイメモ">
      <div class="panel-head">
        <h2 class="panel-title">マイメモ</h2>
        {#if memoSaved && !memoDirty}
          <span class="saved-label">保存しました ✓</span>
        {/if}
      </div>

      <textarea
        class="memo-textarea"
        rows="3"
        placeholder="味のアレンジや次回の調整メモを残せます..."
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

    <section class="danger-zone" aria-label="レシピの削除">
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
