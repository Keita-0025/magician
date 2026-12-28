<script lang="ts">
  import { onDestroy } from 'svelte';
  import { getSafeCoverImage } from '../lib/imageCompress';
  import { isRecipePending } from '../lib/recipeEdit';
  import { formatScaledAmount, scaleAmount } from '../lib/scaling';
  import type { Ingredient, Recipe, RecipeChecklistState } from '../lib/types';
  import { createWakeLockManager } from '../lib/wakeLock';

  interface Props {
    recipe: Recipe;
    checklist: RecipeChecklistState;
    unsavedMemo?: string | null;
    onBack: () => void;
    onEdit: (draftMemo?: string) => void;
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
    unsavedMemo = null,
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
  let failedCoverSrc = $state<string | null>(null);

  function normalizeBaseServings(value: number): number {
    return Number.isFinite(value) && value > 0 ? value : 2;
  }

  let lastRecipeId = '';
  let memoSaveSeq = 0;
  $effect(() => {
    const id = recipe.id;
    const nextServings = normalizeBaseServings(recipe.servings);
    const nextMemo = recipe.memo ?? '';

    if (id !== lastRecipeId) {
      lastRecipeId = id;
      memoSaveSeq += 1;
      servingsCustomized = false;
      targetServings = nextServings;
      if (unsavedMemo !== null && unsavedMemo !== undefined) {
        memoDraft = unsavedMemo;
        memoEdited = unsavedMemo !== nextMemo;
      } else {
        memoDraft = nextMemo;
        memoEdited = false;
      }
      memoSaving = false;
      memoSaved = false;
      confirmDelete = false;
      deleting = false;
      showAiNote = false;
      failedCoverSrc = null;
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

  const baseServings = $derived(normalizeBaseServings(recipe.servings));
  const isPending = $derived(isRecipePending(recipe.status));
  const safeCoverImage = $derived(getSafeCoverImage(recipe.cover_image));
  const displayCoverImage = $derived(
    safeCoverImage && safeCoverImage !== failedCoverSrc ? safeCoverImage : null,
  );

  $effect(() => {
    if (failedCoverSrc !== null && safeCoverImage !== failedCoverSrc) {
      failedCoverSrc = null;
    }
  });

  const servingOptions = $derived.by<number[]>(() => {
    const preset = [1, 2, 3, 4];
    const hasBase = preset.some((n) => Math.abs(n - baseServings) < 0.01);
    const list = hasBase ? preset : [...preset, baseServings];
    return list.sort((a, b) => a - b);
  });

  function formatServingTab(value: number): string {
    const rounded = Number(value.toFixed(2));
    return `${rounded}人`;
  }

  function selectServings(next: number): void {
    targetServings = next;
    servingsCustomized = Math.abs(next - baseServings) > 0.01;
  }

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
    const targetId = recipe.id;
    const submittedDraft = memoDraft;
    const saveSeq = ++memoSaveSeq;
    memoSaving = true;
    memoSaved = false;
    try {
      const ok = await onSaveMemo(targetId, submittedDraft);
      if (recipe.id !== targetId || saveSeq !== memoSaveSeq) return;
      if (ok) {
        if (memoDraft === submittedDraft) {
          memoEdited = false;
          memoSaved = true;
        }
      } else {
        onNotify('メモを保存できませんでした');
      }
    } catch {
      if (recipe.id === targetId && saveSeq === memoSaveSeq) {
        onNotify('メモの保存に失敗しました');
      }
    } finally {
      if (recipe.id === targetId && saveSeq === memoSaveSeq) {
        memoSaving = false;
      }
    }
  }

  async function handleConfirmDelete(): Promise<void> {
    const targetId = recipe.id;
    deleting = true;
    try {
      await onDelete(targetId);
    } finally {
      if (recipe.id === targetId) {
        deleting = false;
      }
    }
  }
</script>

<div class="detail-view">
  <header class="nav-bar nav-bar-bordered">
    <button type="button" class="nav-back-btn" onclick={onBack}>
      <svg viewBox="0 0 20 20" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M12.5 4.5L7 10l5.5 5.5" />
      </svg>
      <span>一覧</span>
    </button>

    <div class="nav-right">
      <button
        type="button"
        class="nav-text-btn"
        disabled={isPending}
        title={isPending ? 'AI解析が完了すると編集できます' : undefined}
        onclick={() => {
          if (isPending) return;
          onEdit(memoDirty ? memoDraft : undefined);
        }}
      >
        編集
      </button>

      <button
        type="button"
        class={recipe.is_favorite ? 'nav-heart-btn is-fav' : 'nav-heart-btn'}
        aria-label={recipe.is_favorite ? 'お気に入り解除' : 'お気に入りに追加'}
        aria-pressed={recipe.is_favorite}
        onclick={() => onToggleFavorite(recipe.id)}
      >
        <svg viewBox="0 0 24 24" width="21" height="21" fill={recipe.is_favorite ? 'currentColor' : 'none'} stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" aria-hidden="true">
          <path d="M12 20.4s-7.5-4.7-7.5-10A4.4 4.4 0 0 1 12 7.5a4.4 4.4 0 0 1 7.5 2.9c0 5.3-7.5 10-7.5 10Z" />
        </svg>
      </button>
    </div>
  </header>

  <main class="detail-main">
    {#if recipe.status === 'processing'}
      <div class="status-strip" role="status">
        <strong>AIがレシピを解析中です</strong>
        <p>材料と手順の整理が終わりしだい自動で表示が更新されます。完了後に編集できます。</p>
      </div>
    {:else if recipe.status === 'enriching'}
      <div class="status-strip" role="status">
        <strong>動画から詳細を補完中</strong>
        <p>先に整理できたレシピを表示しています。完了すると火加減やコツが更新され、編集できるようになります。</p>
      </div>
    {:else if recipe.status === 'failed'}
      <div class="status-strip status-strip-error" role="alert">
        <strong>解析を完了できませんでした</strong>
        <p>{recipe.error_message || '投稿内容からレシピを読み取れませんでした。'}</p>
      </div>
    {/if}

    {#if displayCoverImage}
      <div class="hero-media">
        <img
          src={displayCoverImage}
          alt={recipe.title}
          class="hero-photo"
          onerror={() => {
            failedCoverSrc = displayCoverImage;
          }}
        />
        {#if safeSourceUrl}
          <a
            href={safeSourceUrl}
            target="_blank"
            rel="noopener noreferrer"
            class="hero-source-overlay"
          >
            <svg viewBox="0 0 12 12" width="10" height="10" fill="currentColor" aria-hidden="true">
              <path d="M2.5 1.8l7.5 4.2-7.5 4.2V1.8z" />
            </svg>
            <span>元動画を見る</span>
          </a>
        {/if}
      </div>
    {/if}

    <section class="title-block">
      <h1 class="detail-title">{recipe.title}</h1>

      {#if recipe.summary}
        <p class="detail-summary">{recipe.summary}</p>
      {/if}

      <div class="title-meta-row">
        <div class="title-meta-left">
          {#if recipe.cook_time_minutes !== null}
            <span>約{recipe.cook_time_minutes}分</span>
          {/if}
          {#if recipe.is_generated_recipe}
            <button
              type="button"
              class="ai-inline-btn"
              aria-expanded={showAiNote}
              onclick={() => (showAiNote = !showAiNote)}
            >
              AI再現
            </button>
          {/if}
        </div>

        <button
          type="button"
          class="wakelock-toggle"
          role="switch"
          aria-checked={wakeLockActive}
          onclick={handleToggleWakeLock}
        >
          <span class="wakelock-label">画面ON固定</span>
          <span class={wakeLockActive ? 'toggle-track on' : 'toggle-track'} aria-hidden="true">
            <span class="toggle-thumb"></span>
          </span>
        </button>
      </div>

      {#if recipe.is_generated_recipe && showAiNote}
        <p class="ai-inline-note">
          元の投稿に詳しい分量の記載が少なかったため、AIが再現したレシピです。お好みに合わせて味を調整してください。
        </p>
      {/if}

      {#if (!displayCoverImage && safeSourceUrl) || (!safeSourceUrl && recipe.source_author)}
        <div class="detail-source-inline">
          {#if !displayCoverImage && safeSourceUrl}
            <a
              href={safeSourceUrl}
              target="_blank"
              rel="noopener noreferrer"
              class="source-text-link"
            >
              <svg viewBox="0 0 12 12" width="10" height="10" fill="currentColor" aria-hidden="true">
                <path d="M2.5 1.8l7.5 4.2-7.5 4.2V1.8z" />
              </svg>
              <span>{recipe.source_author ? `${recipe.source_author} の元動画を見る` : '元動画を見る'}</span>
            </a>
          {:else if recipe.source_author}
            <span class="source-static">出典: {recipe.source_author}</span>
          {/if}
        </div>
      {/if}

      {#if recipe.tags.length > 0}
        <div class="detail-tags-line">
          {#each recipe.tags as tag (tag)}
            <span class="detail-tag-text">#{tag}</span>
          {/each}
        </div>
      {/if}
    </section>

    <div class="section-band" aria-hidden="true"></div>

    <section class="content-block" aria-label="材料">
      <div class="section-head">
        <div class="section-head-left">
          <h2 class="section-heading">材料</h2>
          {#if checkedIngredientCount > 0}
            <button
              type="button"
              class="reset-link-btn"
              onclick={() => onResetIngredients(recipe.id)}
            >
              リセット
            </button>
          {/if}
        </div>

        <div class="serving-tabs" role="group" aria-label="人数切替">
          {#each servingOptions as count (count)}
            <button
              type="button"
              class={Math.abs(targetServings - count) < 0.01 ? 'serving-tab active' : 'serving-tab'}
              aria-pressed={Math.abs(targetServings - count) < 0.01}
              onclick={() => selectServings(count)}
            >
              {formatServingTab(count)}
            </button>
          {/each}
        </div>
      </div>

      {#if recipe.ingredients.length === 0}
        <p class="empty-inline">材料情報はまだ登録されていません。</p>
      {:else}
        {#each ingredientGroups as group (group.groupName ?? '__default__')}
          <div class="ing-group">
            {#if hasNamedGroups}
              <h3 class="ing-group-title">{group.groupName ?? '基本の材料'}</h3>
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
                    <span class={item.checked ? 'ing-circle checked' : 'ing-circle'} aria-hidden="true">
                      {#if item.checked}
                        <svg viewBox="0 0 14 14" width="11" height="11" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
                          <path d="M2.5 7.3l2.8 2.9 6.2-6.4" />
                        </svg>
                      {/if}
                    </span>

                    <span class="ing-name-col">
                      <span class="ing-name">{item.ingredient.name}</span>
                      {#if item.ingredient.note}
                        <span class="ing-note">{item.ingredient.note}</span>
                      {/if}
                    </span>

                    <span class="ing-amount">
                      {item.amountText}{item.ingredient.unit}
                    </span>
                  </button>
                </li>
              {/each}
            </ul>
          </div>
        {/each}
      {/if}
    </section>

    <div class="section-band" aria-hidden="true"></div>

    <section class="content-block" aria-label="作り方">
      <div class="section-head">
        <h2 class="section-heading">作り方</h2>
        <div class="steps-head-right">
          {#if completedStepCount > 0}
            <button
              type="button"
              class="reset-link-btn"
              onclick={() => onResetSteps(recipe.id)}
            >
              リセット
            </button>
          {/if}
          {#if sortedSteps.length > 0}
            <span class="steps-counter" aria-live="polite">
              {completedStepCount} / {sortedSteps.length}
            </span>
          {/if}
        </div>
      </div>

      {#if sortedSteps.length === 0}
        <p class="empty-inline">手順情報はまだ登録されていません。</p>
      {:else}
        <ol class="steps-list">
          {#each sortedSteps as step (step.order)}
            <li>
              <button
                type="button"
                class={step.done ? 'step-row done' : 'step-row'}
                aria-pressed={step.done}
                onclick={() => onToggleStep(recipe.id, step.order)}
              >
                <span class={step.done ? 'step-num done' : 'step-num'} aria-hidden="true">
                  {step.order}
                </span>

                <span class="step-body">
                  <span class="step-text">{step.instruction}</span>
                  {#if step.tip}
                    <span class="step-tip">コツ: {step.tip}</span>
                  {/if}
                </span>
              </button>
            </li>
          {/each}
        </ol>
      {/if}
    </section>

    <div class="section-band" aria-hidden="true"></div>

    <section class="content-block" aria-label="マイメモと削除">
      <div class="section-head">
        <h2 class="section-heading">マイメモ</h2>
        {#if memoSaved && !memoDirty}
          <span class="memo-saved-text">保存しました</span>
        {/if}
      </div>

      <textarea
        class="memo-textarea"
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
          class="accent-btn"
          disabled={!memoDirty || memoSaving}
          onclick={handleSaveMemo}
        >
          {memoSaving ? '保存中...' : 'メモを保存'}
        </button>
      </div>

      <div class="delete-block">
        {#if !confirmDelete}
          <button
            type="button"
            class="delete-text-btn"
            onclick={() => (confirmDelete = true)}
          >
            このレシピを削除する
          </button>
        {:else}
          <div class="delete-confirm-box" role="alert">
            <p>「{recipe.title}」を削除しますか？元には戻せません。</p>
            <div class="delete-confirm-actions">
              <button
                type="button"
                class="inline-outline-btn"
                disabled={deleting}
                onclick={() => (confirmDelete = false)}
              >
                キャンセル
              </button>
              <button
                type="button"
                class="delete-confirm-btn"
                disabled={deleting}
                onclick={handleConfirmDelete}
              >
                {deleting ? '削除中...' : '削除する'}
              </button>
            </div>
          </div>
        {/if}
      </div>
    </section>
  </main>
</div>
